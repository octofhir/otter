//! Direct lexical bindings of suspended named async functions.
//!
//! # Contents
//! Verify scope descriptors, encode each environment once and bind the
//! resulting ordinals to receiver-owned closures.
//!
//! # Invariants
//! Every slot must be addressed by the authorized function. No parent,
//! eval extension or internal slot crosses the boundary. Distinct donor
//! contexts must remain distinct and shared ones must remain shared.
//!
//! # See also
//! [`crate::context::write_slot`] owns barriers and watch invalidation.

use super::{
    Encoder, Field, Interpreter, Local, MAX_SLOTS, NativeError, NativeScope, UNSUPPORTED, Value,
};
use otter_bytecode::{ContextCoord, SlotKind};
use std::fmt::Write;

pub(super) fn context(vm: &Interpreter, callee: Value) -> Option<Value> {
    let value = callee.as_closure(vm.gc_heap())?.context(vm.gc_heap());
    value.as_context()?;
    Some(value)
}

pub(super) struct Layout {
    pub(super) reg: usize,
    used: super::live::Live,
    count: usize,
}

impl Layout {
    pub(super) fn new(reg: u16) -> Self {
        Self {
            reg: reg.into(),
            used: Default::default(),
            count: 0,
        }
    }

    pub(super) fn record(&mut self, reg: u16, coord: i32) -> Option<()> {
        let coord = ContextCoord::from_imm32(coord)?;
        let slot = usize::from(coord.slot);
        if self.reg != usize::from(reg) || coord.depth != 0 || slot >= MAX_SLOTS {
            return None;
        }
        if !self.used.contains(slot) {
            self.used.set(slot, true)?;
            self.count += 1;
        }
        Some(())
    }

    pub(super) fn describe(
        &self,
        vm: &Interpreter,
        callee: Value,
        layout: &mut String,
    ) -> Option<()> {
        let handle = context(vm, callee)?.as_context()?;
        let heap = vm.gc_heap();
        heap.read_payload(handle, |body| {
            (body.parent_handle().is_none()
                && !body.has_extension_word()
                && self.count > 0
                && body.slots().len() == self.count
                && !body.slots().iter().any(|v| v.is_hole()))
            .then_some(())
        })?;
        let (owner, index) = crate::context::scope_identity(heap, handle);
        let code = vm.function_context(None, owner).ok()?;
        let scope = code.function(owner)?.scopes.get(usize::from(index))?;
        if scope.slots.len() != self.count {
            return None;
        }
        write!(layout, " scope{:?}", scope.kind).ok()?;
        for (i, slot) in scope.slots.iter().enumerate() {
            if !self.used.contains(i)
                || slot.exported
                || !matches!(
                    slot.kind,
                    SlotKind::Var | SlotKind::Param { .. } | SlotKind::Let | SlotKind::Const
                )
            {
                return None;
            }
            write!(layout, " {:?}.{}:{}", slot.kind, slot.name.len(), slot.name).ok()?;
        }
        Some(())
    }

    pub(super) fn capture(
        &self,
        vm: &Interpreter,
        encoder: &mut Encoder,
        callee: Value,
        regs: &[Value],
    ) -> Result<(), &'static str> {
        let handle = context(vm, callee)
            .and_then(Value::as_context)
            .ok_or(UNSUPPORTED)?;
        if regs.get(self.reg).and_then(|v| v.as_context()) != Some(handle) {
            return Err(UNSUPPORTED);
        }
        let next = encoder.environments.len();
        let id = *encoder.environments.entry(handle.raw()).or_insert(next);
        encoder.output.u32(id as u32);
        if id == next {
            encoder.count(self.count)?;
            for i in 0..self.count {
                let v =
                    crate::context::read_slot(vm.gc_heap(), handle, i as u16).ok_or(UNSUPPORTED)?;
                encoder.value(vm, v)?;
            }
        }
        Ok(())
    }
}

pub(in crate::snapshot::data) struct Environments<'a, 's> {
    slots: &'a [Vec<Field<'a>>],
    bound: Vec<Option<Local<'s>>>,
}

impl<'a, 's> Environments<'a, 's> {
    pub(in crate::snapshot::data) fn new(slots: &'a [Vec<Field<'a>>]) -> Self {
        Self {
            slots,
            bound: vec![None; slots.len()],
        }
    }

    pub(super) fn bind(
        &mut self,
        scope: &mut NativeScope<'s, '_>,
        shells: &[Local<'s>],
        callee: Local<'s>,
        id: usize,
        layout: &Layout,
    ) -> Result<(), NativeError> {
        let mismatch = || NativeError::TypeError {
            name: "async checkpoint",
            reason: "incompatible lexical environment".into(),
        };
        let fields = self.slots.get(id).ok_or_else(mismatch)?;
        if fields.len() != layout.count {
            return Err(mismatch());
        }
        let previous = scope.with_turn_parts(|vm, _| {
            let current = context(vm, vm.escape_scoped(callee))?.as_context()?;
            self.bound.iter().position(|other| {
                other.is_some_and(|local| {
                    context(vm, vm.escape_scoped(local)).and_then(Value::as_context)
                        == Some(current)
                })
            })
        });
        if previous.is_some() || self.bound[id].is_some() {
            return (previous == Some(id)).then_some(()).ok_or_else(mismatch);
        }
        let values = fields
            .iter()
            .map(|f| f.materialize(scope, shells))
            .collect::<Result<Vec<_>, _>>()?;
        scope.with_turn_parts(|vm, _| {
            let handle = context(vm, vm.escape_scoped(callee))
                .and_then(Value::as_context)
                .ok_or_else(mismatch)?;
            for (i, local) in values.into_iter().enumerate() {
                let value = vm.escape_scoped(local);
                if !crate::context::write_slot(vm.gc_heap_mut(), handle, i as u16, value) {
                    return Err(mismatch());
                }
            }
            Ok(())
        })?;
        self.bound[id] = Some(callee);
        Ok(())
    }
}
