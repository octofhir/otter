//! Bytecode emission for statically resolved name references.
//!
//! # Contents
//! - Direct binding loads, TDZ checks, immutable assignment and register stores.
//! - Single-use reads may probe eval extensions en route to a static slot.
//! - [`VarTarget`] stores for eval and Annex B variable-scope writes.
//! - `this` reads and `super()` binds through a `DerivedThis` slot.
//! - module export mirroring decided from the resolved module binding.
//!
//! # Invariants
//! - A statically uninitialized own binding reads or writes as `TdzError`;
//!   an outer slot or switch slot whose kind can hold the hole uses the
//!   checked form even after a textual initializer.
//! - Immutable bindings reject assignment after the right-hand side ran,
//!   with a TDZ check first when the slot can still hold the hole.
//! - Only a store to a locally exported module-scope binding mirrors onto
//!   the module environment.
//!
//! # See also
//! - `identifier_reference` for dynamic selection and global operations.
//! - `compiler` for resolution and the static chain walk.

use crate::compiler::{Access, MODULE_ENV_BINDING, Resolved, ScopeLocation, VarTarget};
use crate::function_context::ThisBinding;
use crate::scope::CtxReg;
use crate::*;
use otter_bytecode::{ContextCoord, ScopeKind, SlotKind};

#[derive(PartialEq, Eq)]
enum AssignmentPolicy {
    Mutable,
    ImmutableThrow,
    ImmutableIgnore,
}

impl Compiler<'_> {
    // ------------------------------------------------------------------
    // Emission of resolved references
    // ------------------------------------------------------------------

    fn coord(depth: u16, slot: u16) -> i32 {
        ContextCoord { depth, slot }.to_imm32()
    }

    /// Read a resolved binding into `dst`.
    pub(crate) fn emit_binding_load(
        &mut self,
        dst: u16,
        name: &str,
        resolved: &Resolved,
        span: (u32, u32),
    ) {
        let info = resolved.info;
        if let (Access::Own, false) = (resolved.access, info.initialized) {
            // Statically before the binding's initialization.
            self.emit(
                Op::TdzError,
                [Operand::Imm32(info.storage.diagnostic_index())],
                span,
            );
            return;
        }
        if let (Some(site), Some(slot)) = (resolved.lookup, resolved.slot()) {
            let name_idx = self.intern_string_constant(name);
            self.emit_ctx(
                Op::LoadLookupSlot,
                [
                    Operand::Register(dst),
                    Operand::Register(0),
                    Operand::ConstIndex(name_idx),
                    Operand::Imm32(Self::coord(site.depth, slot)),
                ],
                1,
                site.base,
                span,
            );
            return;
        }
        match resolved.access {
            Access::Own => {
                let scope_index = match resolved.location {
                    ScopeLocation::Frame { scope, .. } => scope,
                    ScopeLocation::Chain { .. } => 0,
                };
                if self.own_access_needs_check(&info, scope_index) {
                    self.emit_load_storage_checked(dst, info.storage, span);
                } else {
                    self.emit_load_storage(dst, info.storage, span);
                }
            }
            Access::Outer { depth, slot } => {
                let op = if info.kind.initial_hole() {
                    Op::LoadContextSlotChecked
                } else {
                    Op::LoadContextSlot
                };
                self.emit_ctx(
                    op,
                    [
                        Operand::Register(dst),
                        Operand::Register(0),
                        Operand::Imm32(Self::coord(depth, slot)),
                    ],
                    1,
                    CtxReg::Closure,
                    span,
                );
            }
        }
    }

    /// The frame register of a mutable own binding that an update can rewrite
    /// in place: no eval extension can intercept the name, its initialization
    /// dominates this point, and a store into it needs no check.
    pub(crate) fn plain_register_binding(&self, resolved: &Resolved) -> Option<u16> {
        if resolved.lookup.is_some()
            || resolved.access != Access::Own
            || !resolved.info.initialized
            || self.assignment_policy(&resolved.info) != AssignmentPolicy::Mutable
        {
            return None;
        }
        let ScopeLocation::Frame { scope, .. } = resolved.location else {
            return None;
        };
        if self.own_access_needs_check(&resolved.info, scope) {
            return None;
        }
        match resolved.info.storage {
            crate::scope::BindingStorage::Register { reg } => Some(reg),
            crate::scope::BindingStorage::Slot { .. } => None,
        }
    }

    /// Assignment policy of a resolved binding under the current strictness.
    fn assignment_policy(&self, info: &BindingInfo) -> AssignmentPolicy {
        if info.fn_self_name {
            if self.is_strict {
                AssignmentPolicy::ImmutableThrow
            } else {
                AssignmentPolicy::ImmutableIgnore
            }
        } else if info.is_const || matches!(info.kind, SlotKind::Const | SlotKind::Class) {
            AssignmentPolicy::ImmutableThrow
        } else {
            AssignmentPolicy::Mutable
        }
    }

    /// Assignment to a resolved binding.
    pub(crate) fn emit_binding_assign(
        &mut self,
        value: u16,
        name: &str,
        resolved: &Resolved,
        span: (u32, u32),
    ) {
        let info = resolved.info;
        let fallback = self.assignment_policy(&info);
        debug_assert!(resolved.lookup.is_none());
        // §6.2.5.5 — a binding still in its TDZ raises ReferenceError
        // before any immutability TypeError.
        if resolved.access == Access::Own && !info.initialized {
            self.emit(
                Op::TdzError,
                [Operand::Imm32(info.storage.diagnostic_index())],
                span,
            );
            return;
        }
        match fallback {
            AssignmentPolicy::ImmutableThrow => {
                match resolved.access {
                    Access::Own => {
                        let ScopeLocation::Frame { scope, .. } = resolved.location else {
                            unreachable!("an own binding belongs to the current frame")
                        };
                        if self.own_access_needs_check(&info, scope) {
                            let probe = self.alloc_scratch();
                            self.emit_load_storage_checked(probe, info.storage, span);
                        }
                    }
                    Access::Outer { depth, slot } if info.kind.initial_hole() => {
                        let probe = self.alloc_scratch();
                        self.emit_ctx(
                            Op::LoadContextSlotChecked,
                            [
                                Operand::Register(probe),
                                Operand::Register(0),
                                Operand::Imm32(Self::coord(depth, slot)),
                            ],
                            1,
                            CtxReg::Closure,
                            span,
                        );
                    }
                    Access::Outer { .. } => {}
                }
                self.emit_throw_error(
                    otter_bytecode::ErrorKind::TypeError,
                    &format!("Assignment to constant variable '{name}'."),
                    span,
                );
                return;
            }
            AssignmentPolicy::ImmutableIgnore => return,
            AssignmentPolicy::Mutable => {}
        }
        match resolved.access {
            Access::Own => {
                let scope_index = match resolved.location {
                    ScopeLocation::Frame { scope, .. } => scope,
                    ScopeLocation::Chain { .. } => 0,
                };
                if self.own_access_needs_check(&info, scope_index) {
                    self.emit_store_storage_checked(value, info.storage, span);
                } else {
                    self.emit_store_storage(value, info.storage, span);
                }
            }
            Access::Outer { depth, slot } => {
                let op = if info.kind.initial_hole() {
                    Op::StoreContextSlotChecked
                } else {
                    Op::StoreContextSlot
                };
                self.emit_ctx(
                    op,
                    [
                        Operand::Register(value),
                        Operand::Register(0),
                        Operand::Imm32(Self::coord(depth, slot)),
                    ],
                    1,
                    CtxReg::Closure,
                    span,
                );
            }
        }
    }

    /// Store into a variable-scope target (function hoisting and Annex B
    /// sync inside a sloppy eval; own-frame var bindings elsewhere).
    pub(crate) fn emit_var_target_store(
        &mut self,
        value: u16,
        name: &str,
        target: VarTarget,
        span: (u32, u32),
    ) {
        match target {
            VarTarget::Own(storage) => self.emit_store_storage(value, storage, span),
            VarTarget::Outer { depth, slot } => self.emit_ctx(
                Op::StoreContextSlot,
                [
                    Operand::Register(value),
                    Operand::Register(0),
                    Operand::Imm32(Self::coord(depth, slot)),
                ],
                1,
                CtxReg::Closure,
                span,
            ),
            VarTarget::Extension { depth } => {
                let name_idx = self.intern_string_constant(name);
                self.emit_ctx(
                    Op::StoreVarScope,
                    [
                        Operand::Register(value),
                        Operand::Register(0),
                        Operand::ConstIndex(name_idx),
                        Operand::Imm32(i32::from(depth)),
                    ],
                    1,
                    CtxReg::Closure,
                    span,
                );
            }
        }
    }

    /// Internal names are not source identifiers. Dynamic environments
    /// cannot shadow them, even in sloppy functions containing direct eval.
    pub(crate) fn load_internal(&mut self, name: &str, span: (u32, u32)) -> Option<u16> {
        let binding = self.resolve_internal(name)?;
        let dst = self.alloc_scratch();
        self.emit_binding_load(dst, name, &binding, span);
        Some(dst)
    }

    /// Load a hidden slot in the declaring scope of another binding.
    pub(crate) fn load_sibling(
        &mut self,
        anchor: &Resolved,
        name: &str,
        span: (u32, u32),
    ) -> Option<u16> {
        let binding = self.sibling_slot(anchor, name)?;
        let dst = self.alloc_scratch();
        self.emit_binding_load(dst, name, &binding, span);
        Some(dst)
    }

    // ------------------------------------------------------------------
    // `this` and `super()`
    // ------------------------------------------------------------------

    /// An own slot has a fixed register. Only a captured slot needs a
    /// lexical depth, measured from the closure context just like a name.
    fn this_slot(&self) -> Option<(CtxReg, i32)> {
        match self.this_binding {
            ThisBinding::Frame => None,
            ThisBinding::Own { ctx, slot } => Some((CtxReg::Reg(ctx), Self::coord(0, slot))),
            ThisBinding::Outer => {
                let resolved = self.resolve_name("this")?;
                let Access::Outer { depth, slot } = resolved.access else {
                    unreachable!("only a derived constructor owns a this slot")
                };
                debug_assert_eq!(resolved.info.kind, SlotKind::DerivedThis);
                Some((CtxReg::Closure, Self::coord(depth, slot)))
            }
        }
    }

    /// Read the current `this` binding into `dst`.
    pub(crate) fn emit_load_this(&mut self, dst: u16, span: (u32, u32)) {
        if let Some((ctx, coord)) = self.this_slot() {
            self.emit_ctx(
                Op::LoadContextSlotChecked,
                [
                    Operand::Register(dst),
                    Operand::Register(0),
                    Operand::Imm32(coord),
                ],
                1,
                ctx,
                span,
            );
        } else {
            self.reads_receiver = true;
            self.emit(Op::LoadThis, [Operand::Register(dst)], span);
        }
    }

    /// BindThisValue (§9.1.1.3.1) after a `super(...)` construct.
    pub(crate) fn emit_bind_this(&mut self, value: u16, span: (u32, u32)) {
        if let Some((ctx, coord)) = self.this_slot() {
            self.emit_ctx(
                Op::BindThisContextSlot,
                [
                    Operand::Register(value),
                    Operand::Register(0),
                    Operand::Imm32(coord),
                ],
                1,
                ctx,
                span,
            );
        } else {
            self.emit(Op::BindThisValue, [Operand::Register(value)], span);
        }
    }

    // ------------------------------------------------------------------
    // Module export mirroring
    // ------------------------------------------------------------------

    /// Consume the binding selected before its initializer. Declarations
    /// never fall through to with objects or the global object.
    pub(crate) fn initialize_declaration(
        &mut self,
        name: &str,
        binding: Option<BindingInfo>,
        value: u16,
        span: (u32, u32),
    ) -> Result<(), CompileError> {
        if let Some(info) = binding {
            self.emit_store_storage(value, info.storage, span);
            self.mark_initialized(name);
            self.emit_module_export_mirror(name, value, span);
        } else if self.stack.len() == 1
            && self.scopes.len() == 1
            && self.script_global_lexicals.contains(name)
        {
            let index = self.intern_string_constant(name);
            self.emit(
                Op::InitGlobalLex,
                [Operand::Register(value), Operand::ConstIndex(index)],
                span,
            );
        } else {
            return Err(CompileError::Unsupported {
                node: format!("missing declaration for `{name}`"),
                span,
            });
        }
        Ok(())
    }

    /// Declaration initialization owns a binding in the current scope.
    pub(crate) fn emit_module_export_mirror(&mut self, name: &str, value: u16, span: (u32, u32)) {
        if self.scopes.len() == 1
            && self
                .module_state
                .as_ref()
                .is_some_and(|state| state.exported_names.contains(name))
        {
            self.emit_store_property(0, name, value, span);
        }
    }

    /// Use the exact binding chosen before the RHS, including its context
    /// depth. A shadowing local never publishes a module write.
    pub(crate) fn emit_assignment_mirror(
        &mut self,
        name: &str,
        resolved: &Resolved,
        value_reg: u16,
        span: (u32, u32),
    ) {
        let exported = match resolved.location {
            ScopeLocation::Frame { frame, scope: 0 } => self.stack[frame]
                .module_state
                .as_ref()
                .is_some_and(|state| state.exported_names.contains(name)),
            ScopeLocation::Chain { hop } => self
                .eval_chain
                .and_then(|c| c.scopes.get(hop))
                .is_some_and(|scope| {
                    scope.descriptor.kind == ScopeKind::Module
                        && resolved
                            .slot()
                            .is_some_and(|slot| scope.descriptor.slots[slot as usize].exported)
                }),
            ScopeLocation::Frame { .. } => false,
        };
        if !exported {
            return;
        }
        match resolved.access {
            Access::Own => self.emit_store_property(0, name, value_reg, span),
            Access::Outer { .. } => {
                if let Some(env) = self.load_sibling(resolved, MODULE_ENV_BINDING, span) {
                    self.emit_store_property(env, name, value_reg, span);
                }
            }
        }
    }

    /// Mirror `value_reg` onto `module_env.default`.
    pub(crate) fn emit_module_export_default_mirror(&mut self, value_reg: u16, span: (u32, u32)) {
        if self
            .stack
            .first()
            .and_then(|f| f.module_state.as_ref())
            .is_none()
        {
            return;
        }
        let Some(env_reg) = self.load_internal(MODULE_ENV_BINDING, span) else {
            return;
        };
        self.emit_store_property(env_reg, "default", value_reg, span);
    }

    /// Load the module environment object.
    pub(crate) fn load_module_env(&mut self, span: (u32, u32)) -> Option<u16> {
        self.load_internal(MODULE_ENV_BINDING, span)
    }
}
