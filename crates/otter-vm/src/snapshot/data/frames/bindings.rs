//! Nested lexical bindings of suspended named functions.
//!
//! # Contents
//! Verify scope descriptors, encode each environment once and bind the
//! resulting ordinals to receiver-owned closures.
//!
//! # Invariants
//! Every slot must be addressed by the authorized function. No eval
//! extension or internal slot crosses the boundary. Shared environments stay
//! shared, and independent environments retain separate storage.
//!
//! # See also
//! [`crate::context::write_slot`] owns barriers and watch invalidation.

use super::{
    Encoder, Field, Interpreter, Local, MAX_SLOTS, NativeError, NativeScope, UNSUPPORTED, Value,
};
use crate::context::{ContextHandle, parent, walk};
use crate::heap_read::inspect;
use otter_bytecode::{ContextCoord, SlotKind};
use std::{collections::HashSet, fmt::Write};

pub(super) const MAX_DEPTH: usize = 32;

pub(super) fn context(vm: &Interpreter, callee: Value) -> Option<Value> {
    let value = callee.as_closure(vm.gc_heap())?.context(vm.gc_heap());
    value.as_context()?;
    Some(value)
}

pub(super) struct Layout {
    pub(super) reg: usize,
    levels: Vec<Level>,
}

#[derive(Default)]
struct Level {
    used: super::live::Live,
    count: usize,
}

impl Layout {
    pub(super) fn new(reg: u16) -> Self {
        Self {
            reg: reg.into(),
            levels: Vec::new(),
        }
    }

    pub(super) fn record(&mut self, reg: u16, coord: i32) -> Option<()> {
        let coord = ContextCoord::from_imm32(coord)?;
        let slot = usize::from(coord.slot);
        if self.reg != usize::from(reg)
            || usize::from(coord.depth) >= MAX_DEPTH
            || slot >= MAX_SLOTS
        {
            return None;
        }
        let depth = usize::from(coord.depth);
        if self.levels.len() <= depth {
            self.levels.resize_with(depth + 1, Level::default);
        }
        let level = &mut self.levels[depth];
        if !level.used.contains(slot) {
            level.used.set(slot, true)?;
            level.count += 1;
        }
        Some(())
    }

    pub(super) fn describe(
        &self,
        vm: &Interpreter,
        callee: Value,
        layout: &mut String,
    ) -> Option<()> {
        let mut next = context(vm, callee)?.as_context();
        for level in &self.levels {
            let handle = next?;
            level.describe(vm, handle, layout)?;
            next = parent(vm.gc_heap(), handle);
        }
        next.is_none().then_some(())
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
        encoder.count(self.levels.len())?;
        // Emit parents first so the decoder can verify each shared edge
        // as it reads it. Capture holds an immutable heap throughout.
        let chain: smallvec::SmallVec<[_; 4]> =
            std::iter::successors(Some(handle), |&h| parent(vm.gc_heap(), h))
                .take(self.levels.len())
                .collect();
        for (&current, level) in chain.iter().zip(&self.levels).rev() {
            let ordinal = encoder.environments.len();
            let id = *encoder.environments.entry(current.raw()).or_insert(ordinal);
            encoder.output.u32(id as u32);
            if id == ordinal {
                encoder.count(level.count)?;
                for i in 0..level.count {
                    let value = crate::context::read_slot(vm.gc_heap(), current, i as u16)
                        .ok_or(UNSUPPORTED)?;
                    encoder.value(vm, value)?;
                }
            }
        }
        Ok(())
    }
}

impl Level {
    fn describe(&self, vm: &Interpreter, handle: ContextHandle, layout: &mut String) -> Option<()> {
        let heap = vm.gc_heap();
        let (owner, index) = inspect(heap, handle, |pin| {
            pin.read_words(|body, words| {
                (self.count > 0
                    && usize::from(body.slot_count) == self.count
                    && !body.has_extension_word()
                    && words.len() == self.count
                    && !words.contains(&Value::hole().to_bits()))
                .then(|| (body.scope_function_id, body.scope_index()))
            })
        })?;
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
}

// Keep a traced closure and a distance instead of caching movable offsets.
#[derive(Clone, Copy)]
struct Binding<'s> {
    callee: Local<'s>,
    depth: u16,
}

fn mismatch() -> NativeError {
    NativeError::TypeError {
        name: "frame checkpoint",
        reason: "incompatible lexical environment".into(),
    }
}

impl Binding<'_> {
    fn resolve(self, vm: &Interpreter) -> Result<ContextHandle, NativeError> {
        let base = context(vm, vm.escape_scoped(self.callee))
            .and_then(Value::as_context)
            .ok_or_else(mismatch)?;
        walk(vm.gc_heap(), base, self.depth).ok_or_else(mismatch)
    }
}

pub(in crate::snapshot::data) struct Environment<'a> {
    pub(super) parent: Option<usize>,
    pub(super) fields: Vec<Field<'a>>,
}

pub(in crate::snapshot::data) struct Environments<'a, 's> {
    slots: &'a [Environment<'a>],
    bound: Vec<Option<Binding<'s>>>,
}

impl<'a, 's> Environments<'a, 's> {
    pub(in crate::snapshot::data) fn new(slots: &'a [Environment<'a>]) -> Self {
        Self {
            slots,
            bound: vec![None; slots.len()],
        }
    }

    pub(super) fn bind(
        &mut self,
        scope: &mut NativeScope<'s, '_>,
        callee: Local<'s>,
        chain: &[usize],
        layout: &Layout,
    ) -> Result<(), NativeError> {
        if chain.len() != layout.levels.len() {
            return Err(mismatch());
        }
        scope.with_turn_parts(|vm, _| {
            for (depth, (&id, level)) in chain.iter().zip(&layout.levels).enumerate() {
                if self.slots.get(id).ok_or_else(mismatch)?.fields.len() != level.count {
                    return Err(mismatch());
                }
                let binding = Binding {
                    callee,
                    depth: depth as u16,
                };
                if let Some(previous) = self.bound[id] {
                    if previous.resolve(vm)? != binding.resolve(vm)? {
                        return Err(mismatch());
                    }
                } else {
                    self.bound[id] = Some(binding);
                }
            }
            Ok(())
        })
    }

    pub(in crate::snapshot::data) fn install(
        self,
        scope: &mut NativeScope<'s, '_>,
        shells: &[Local<'s>],
    ) -> Result<(), NativeError> {
        if self.bound.is_empty() {
            return Ok(());
        }
        let values = self
            .slots
            .iter()
            .flat_map(|env| &env.fields)
            .map(|v| v.materialize(scope, shells))
            .collect::<Result<Vec<_>, _>>()?;
        // No VM allocation after resolving the handles. Check injectivity in
        // one pass before writing any slot, even when links precede jobs.
        scope.with_turn_parts(|vm, _| {
            let mut seen = HashSet::with_capacity(self.bound.len());
            let mut targets = Vec::with_capacity(self.bound.len());
            for binding in self.bound {
                let handle = binding.ok_or_else(mismatch)?.resolve(vm)?;
                if !seen.insert(handle.raw()) {
                    return Err(mismatch());
                }
                targets.push(handle);
            }
            let mut values = values.into_iter();
            for (handle, env) in targets.into_iter().zip(self.slots) {
                for i in 0..env.fields.len() {
                    let value = vm.escape_scoped(values.next().ok_or_else(mismatch)?);
                    if !crate::context::write_slot(vm.gc_heap_mut(), handle, i as u16, value) {
                        return Err(mismatch());
                    }
                }
            }
            Ok(())
        })
    }
}
