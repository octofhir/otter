//! Resolve a source identifier once and retain its selected environment.
//!
//! # Contents
//! - [IdentifierReference] lowers reads, calls, updates, assignments and delete.
//! - [select_environment] interleaves eval probes with observable with traps.
//! - Static read operands and numeric hints reuse the resolved binding.
//! - [Target] owns the static fallback and any pre-RHS global existence proof.
//!
//! # Invariants
//! - Only the selected environment may observe GetValue or PutValue. A new
//!   binding introduced during the RHS cannot redirect an earlier reference.
//! - Registers keep object and extension owners traced across effects. The
//!   name is a source constant, never a cached index into a mutable extension.
//! - Only the lexical branch may update a live module export.
//!
//! # See also
//! [crate::compiler] walks scopes. [crate::binding_emit] owns lexical slots.
//! [crate::with_statement] implements object environment record operations.

use crate::compiler::{IdentifierResolution, LookupSite, Resolved};
use crate::*;
use Operand::{ConstIndex as K, Imm32 as I, Register as R};
use otter_bytecode::ErrorKind;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum IdentifierUse {
    Read,
    Assignment,
    ReadModifyWrite,
    Var,
    Delete,
}

pub(crate) struct IdentifierReference<'a> {
    pub(crate) name: &'a str,
    dynamic: Option<Dynamic>,
    target: Target,
}

struct Dynamic {
    key: u32,
    object: Option<u16>,
    extension: Option<u16>,
}

enum Target {
    Lexical(Resolved),
    Import { op: Op, url: u32, operand: Operand },
    Global { key: u32, store: GlobalStore },
    // A single read can consume the matching entry during the walk.
    LookupGlobal { key: u32, site: LookupSite },
    Undefined,
    Number(f64),
}

enum GlobalStore {
    Assignment,
    Checked(u16),
    DeclaredVar,
}

#[derive(Clone, Copy)]
enum Operation {
    Read(u16),
    Write(u16),
    Delete(u16),
}

impl<'a> IdentifierReference<'a> {
    pub(crate) fn prepare(
        cx: &mut Compiler,
        name: &'a str,
        usage: IdentifierUse,
        span: (u32, u32),
    ) -> Result<Self, CompileError> {
        let mut resolution = cx.resolve_identifier(name, span)?;
        let read = usage == IdentifierUse::Read;
        let global = resolution.binding.is_none();
        let import = if global {
            cx.requests
                .and_then(|requests| Some((requests, requests.binding(name)?)))
        } else {
            None
        };
        let direct = resolution.objects.is_empty();
        if read && direct && global && import.is_none() && resolution.tail.is_none() {
            let constant = match name {
                "undefined" => Some(Target::Undefined),
                "NaN" => Some(Target::Number(f64::NAN)),
                "Infinity" => Some(Target::Number(f64::INFINITY)),
                _ => None,
            };
            if let Some(target) = constant {
                return Ok(Self {
                    name,
                    dynamic: None,
                    target,
                });
            }
        }
        // Single reads without an intervening object have no reference to
        // preserve. LoadLookupSlot and LoadLookupGlobal consume the entry
        // immediately, including its TDZ or typeof fallback.
        let fused = read && direct && import.is_none();
        let dynamic = !fused && (!direct || resolution.tail.is_some());
        if dynamic && let Some(binding) = &mut resolution.binding {
            binding.lookup = None;
        }
        let target = if let Some(binding) = resolution.binding {
            Target::Lexical(binding)
        } else if let Some((requests, binding)) = import {
            use otter_bytecode::NamespaceMode;
            let edge =
                requests
                    .binding_request(binding)
                    .ok_or_else(|| CompileError::Unsupported {
                        node: "invalid import binding".into(),
                        span,
                    })?;
            let deferred = edge.kind == otter_bytecode::ModuleRequestKind::Deferred;
            let url = if let Some(target) = edge.target.as_deref() {
                // A first-call body borrows the defining module’s linked group.
                cx.module.intern_name(target)
            } else {
                cx.module.intern_constant(Constant::ModuleRequest {
                    index: binding.request,
                })
            };
            let (op, operand) = if let Some(name) = &binding.name {
                (Op::LoadImportBinding, K(cx.module.intern_name(name)))
            } else {
                let mode = if deferred {
                    NamespaceMode::Deferred
                } else {
                    NamespaceMode::Namespace
                };
                (Op::ImportNamespace, I(mode as i32))
            };
            Target::Import { op, url, operand }
        } else if fused && let Some(site) = resolution.tail {
            Target::LookupGlobal {
                key: cx.module.intern_name(name),
                site,
            }
        } else {
            let key = cx.module.intern_name(name);
            let store = if usage == IdentifierUse::Assignment && cx.is_strict {
                GlobalStore::Checked(cx.alloc_scratch())
            } else if usage == IdentifierUse::Var
                && cx.stack.len() == 1
                && cx.script_global_vars.contains(name)
            {
                GlobalStore::DeclaredVar
            } else {
                GlobalStore::Assignment
            };
            Target::Global { key, store }
        };
        let dynamic = match target {
            Target::Global {
                key,
                store: GlobalStore::Checked(exists),
            } => select_environment(cx, &resolution, key, Some(exists), span),
            Target::Global { key, .. } if dynamic => {
                select_environment(cx, &resolution, key, None, span)
            }
            _ if dynamic => {
                let key = cx.module.intern_name(name);
                select_environment(cx, &resolution, key, None, span)
            }
            _ => None,
        };
        Ok(Self {
            name,
            dynamic,
            target,
        })
    }

    pub(crate) fn receiver(&self) -> Option<u16> {
        self.dynamic.as_ref()?.object
    }

    /// A read can borrow an immutable register too. Dynamic environment
    /// probes and outer slots must still run their ordinary load.
    pub(crate) fn local_binding(&self) -> Option<BindingInfo> {
        match &self.target {
            Target::Lexical(binding)
                if self.dynamic.is_none()
                    && binding.lookup.is_none()
                    && binding.access == crate::compiler::Access::Own =>
            {
                Some(binding.info)
            }
            _ => None,
        }
    }

    pub(crate) fn register(&self, cx: &Compiler) -> Option<u16> {
        if self.dynamic.is_none()
            && let Target::Lexical(binding) = &self.target
        {
            cx.plain_register_binding(binding)
        } else {
            None
        }
    }

    pub(crate) fn mirror(&self, cx: &mut Compiler, value: u16, span: (u32, u32)) {
        if let Target::Lexical(binding) = &self.target {
            cx.emit_assignment_mirror(self.name, binding, value, span);
        }
    }

    /// Dynamic hits branch around the static operation. Get and Put
    /// dispatch on saved registers without probing the scope chain again.
    fn emit(
        &self,
        cx: &mut Compiler,
        operation: Operation,
        span: (u32, u32),
        fallback: impl FnOnce(&mut Compiler),
    ) {
        let Some(dynamic) = &self.dynamic else {
            return fallback(cx);
        };
        let key = dynamic.key;
        let object_done = dynamic.object.map(|object| {
            let miss = cx.emit_branch_placeholder(Op::JumpIfNullish, Some(object), span);
            match operation {
                Operation::Read(dst) => {
                    emit_with_get_binding_value(cx, dst, object, self.name, key, span)
                }
                Operation::Write(value) => {
                    emit_with_set_mutable_binding(cx, object, self.name, key, value, span)
                }
                Operation::Delete(dst) => {
                    cx.emit(Op::DeleteProperty, [R(dst), R(object), K(key)], span)
                }
            }
            let done = cx.emit_branch_placeholder(Op::Jump, None, span);
            cx.patch_branch_to_here(miss);
            done
        });
        let extension_done = dynamic.extension.map(|owner| {
            let miss = cx.emit_branch_placeholder(Op::JumpIfNullish, Some(owner), span);
            match operation {
                Operation::Read(dst) => {
                    cx.emit(Op::LoadExtension, [R(dst), R(owner), K(key)], span)
                }
                Operation::Write(value) => {
                    let strict = i32::from(cx.is_strict);
                    cx.emit(
                        Op::StoreExtension,
                        [R(value), R(owner), K(key), I(strict)],
                        span,
                    )
                }
                Operation::Delete(dst) => {
                    cx.emit(Op::DeleteExtension, [R(dst), R(owner), K(key)], span)
                }
            }
            let done = cx.emit_branch_placeholder(Op::Jump, None, span);
            cx.patch_branch_to_here(miss);
            done
        });
        fallback(cx);
        for done in [object_done, extension_done].into_iter().flatten() {
            cx.patch_branch_to_here(done);
        }
    }

    pub(crate) fn load(&self, cx: &mut Compiler, dst: u16, typeof_mode: bool, span: (u32, u32)) {
        self.emit(cx, Operation::Read(dst), span, |cx| match &self.target {
            Target::Lexical(binding) => cx.emit_binding_load(dst, self.name, binding, span),
            Target::Import { op, url, operand } => cx.emit(*op, [R(dst), K(*url), *operand], span),
            Target::Global { key, .. } => cx.emit(
                if typeof_mode {
                    Op::LoadGlobalOrUndefined
                } else {
                    Op::LoadGlobalOrThrow
                },
                [R(dst), K(*key)],
                span,
            ),
            Target::LookupGlobal { key, site } => cx.emit_ctx(
                if typeof_mode {
                    Op::TypeofLookupGlobal
                } else {
                    Op::LoadLookupGlobal
                },
                [R(dst), R(0), K(*key), I(i32::from(site.depth))],
                1,
                site.base,
                span,
            ),
            Target::Undefined => cx.emit(Op::LoadUndefined, [R(dst)], span),
            Target::Number(value) => {
                let k = cx.module.intern_number_constant(*value);
                cx.emit(Op::LoadNumber, [R(dst), K(k)], span)
            }
        });
    }

    pub(crate) fn store(self, cx: &mut Compiler, value: u16, span: (u32, u32)) {
        self.emit(cx, Operation::Write(value), span, |cx| match &self.target {
            Target::Lexical(binding) => {
                cx.emit_binding_assign(value, self.name, binding, span);
                self.mirror(cx, value, span);
            }
            Target::Import { .. } => {
                cx.emit_throw_error(
                    ErrorKind::TypeError,
                    &format!("Assignment to constant variable '{}'.", self.name),
                    span,
                );
            }
            Target::Global { key, store } => match store {
                GlobalStore::DeclaredVar => cx.emit(Op::DefineGlobalVar, [K(*key), R(value)], span),
                GlobalStore::Checked(exists) => cx.emit(
                    Op::StoreGlobalChecked,
                    [R(value), K(*key), R(*exists)],
                    span,
                ),
                GlobalStore::Assignment => {
                    let strict = i32::from(cx.is_strict);
                    cx.emit(Op::StoreGlobalBinding, [R(value), K(*key), I(strict)], span)
                }
            },
            _ => unreachable!("read-only lowering for an assignment"),
        });
    }
}

impl Compiler<'_> {
    pub(crate) fn emit_name_delete(
        &mut self,
        name: &str,
        span: (u32, u32),
    ) -> Result<u16, CompileError> {
        if self.is_strict {
            return Err(CompileError::Unsupported {
                node: format!("strict delete of identifier `{name}`"),
                span,
            });
        }
        let dst = self.alloc_scratch();
        let reference = IdentifierReference::prepare(self, name, IdentifierUse::Delete, span)?;
        reference.emit(self, Operation::Delete(dst), span, |cx| {
            match reference.target {
                Target::Global { key, .. } => {
                    cx.emit(Op::DeleteGlobalBinding, [R(dst), K(key)], span)
                }
                _ => cx.emit_boolean(dst, false, span),
            }
        });
        Ok(dst)
    }
}

/// The object register doubles as a call receiver. On extension hits it
/// must be undefined even if a previous with probe loaded a real object.
fn select_environment(
    cx: &mut Compiler,
    resolution: &IdentifierResolution,
    key: u32,
    proof: Option<u16>,
    span: (u32, u32),
) -> Option<Dynamic> {
    let object = (!resolution.objects.is_empty()).then(|| cx.alloc_scratch());
    let mut extension = None;
    let mut object_hits = Vec::new();
    let mut extension_hits = Vec::new();
    let mut skip = 0;
    let mut probe = |cx: &mut Compiler, site: LookupSite, more: bool| {
        let owner = *extension.get_or_insert_with(|| cx.alloc_scratch());
        let count = site.depth - skip;
        cx.emit_ctx(
            Op::ResolveExtension,
            [
                R(owner),
                R(0),
                K(key),
                I(i32::from(skip)),
                I(i32::from(count)),
            ],
            1,
            site.base,
            span,
        );
        skip = site.depth;
        if more {
            let miss = cx.emit_branch_placeholder(Op::JumpIfNullish, Some(owner), span);
            extension_hits.push(cx.emit_branch_placeholder(Op::Jump, None, span));
            cx.patch_branch_to_here(miss);
        }
    };
    if let Some(reg) = object {
        for (binding, segment) in &resolution.objects {
            if let Some(site) = segment {
                probe(cx, *site, true);
            }
            object_hits.push(emit_with_binding_probe(cx, binding, reg, key, span));
        }
    }
    if let Some(site) = resolution.tail {
        probe(cx, site, proof.is_some());
    }
    // Only a miss through the entire chain may observe global HasBinding.
    // Reuse the selection branches, before evaluating any RHS effects.
    if let Some(exists) = proof {
        cx.emit(Op::GlobalBindingExists, [R(exists), K(key)], span);
    }
    for hit in extension_hits {
        cx.patch_branch_to_here(hit);
    }
    if let Some(reg) = object {
        cx.emit(Op::LoadUndefined, [R(reg)], span);
    }
    for hit in object_hits {
        cx.patch_branch_to_here(hit);
    }
    (object.is_some() || extension.is_some()).then_some(Dynamic {
        key,
        object,
        extension,
    })
}
