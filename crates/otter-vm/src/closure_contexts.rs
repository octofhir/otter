//! Monotone source-function context identity for closure specialization.
//!
//! # Contents
//! - [`ClosureContexts`] owns permanent cells and generation subscriptions.
//! - Birth observation and a weak collector-rewritten first-context word.
//!
//! # Invariants
//! - Every eligible source is observed from its first closure birth. A lazy
//!   record, whose body is not compiled yet, is tracked: its first births
//!   precede the body that decides; a compiled body is classified by its
//!   own code, not by the record's placeholder.
//! - A source progresses from unseen to one context to permanently unavailable.
//! - A second context releases the first and fires every subscribed generation.
//!   Reclamation retires source-owning generations before its full census;
//!   unowned observations then expire through ordinary weak processing.
//! - Native allocation accepts an identical context or a many cell; every
//!   other birth misses before effects into the common VM construction owner.
//! - Cells survive generated code, but their observed contexts are weak.
//!   Compilation and installed generations retain their own strong context
//!   constants before using a fact, so collection cannot break an active
//!   generation's dependency.
//! - Losing an unowned context permanently disables its fact before the
//!   collector reuses the dead context's offset.
//!
//! # See also
//! - [`crate::function_ops`] observes the initialized, rewritten context.
//! - [`crate::jit_registry`] verifies facts and owns their subscriptions.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::Value;
use crate::code_dependencies::DependencyFlag;

const GROUP: u32 = 64;

/// Each published group has one stable address. An untracked slot reads
/// as disabled, even when another function has published the group.
struct Cells([AtomicU64; GROUP as usize]);

impl Cells {
    const UNSEEN: u64 = u64::MAX;

    fn cell(&self, id: u32) -> &AtomicU64 {
        &self.0[(id % GROUP) as usize]
    }

    fn classified(&self, id: u32) -> u64 {
        let cell = self.cell(id);
        if cell.load(Ordering::Relaxed) == Value::undefined().to_bits() {
            0
        } else {
            cell.as_ptr() as u64
        }
    }

    fn single(&self, id: u32) -> Option<(u64, Value)> {
        let cell = self.cell(id);
        let bits = cell.load(Ordering::Relaxed);
        (bits != Self::UNSEEN && bits != Value::undefined().to_bits())
            .then(|| (cell.as_ptr() as u64, Value::from_abi_bits(bits)))
    }
}

/// Compiler readers retain typed ownership of the same weak cells as the
/// mutator. Only generated code needs their numeric addresses.
#[derive(Default)]
pub(crate) struct PublishedContexts(rustc_hash::FxHashMap<u32, Arc<Cells>>);

impl PublishedContexts {
    pub(crate) fn classified(&self, id: u32) -> u64 {
        self.0
            .get(&(id / GROUP))
            .map_or(0, |cells| cells.classified(id))
    }

    pub(crate) fn single(&self, id: u32) -> Option<(u64, Value)> {
        self.0.get(&(id / GROUP))?.single(id)
    }
}

#[derive(Default)]
struct ContextGroup {
    classified: u64,
    tracked: u64,
    cells: Option<Arc<Cells>>,
}

/// Only eligible sources materialize cells. Dependency lists are absent
/// until an installed generation subscribes.
#[derive(Default)]
pub(crate) struct ClosureContexts {
    groups: rustc_hash::FxHashMap<u32, ContextGroup>,
    subscribers: rustc_hash::FxHashMap<u32, Vec<Arc<DependencyFlag>>>,
}

impl ClosureContexts {
    fn cells(&self, id: u32) -> Option<&Cells> {
        self.groups.get(&(id / GROUP))?.cells.as_deref()
    }

    fn classify(&mut self, id: u32, eligible: bool) -> u64 {
        let group = self.groups.entry(id / GROUP).or_default();
        let bit = 1 << (id % GROUP);
        if group.classified & bit == 0 {
            group.classified |= bit;
            if eligible {
                let cells = group.cells.get_or_insert_with(|| {
                    Arc::new(Cells(std::array::from_fn(|_| {
                        AtomicU64::new(Value::undefined().to_bits())
                    })))
                });
                cells.cell(id).store(Cells::UNSEEN, Ordering::Relaxed);
                group.tracked |= bit;
            }
        }
        group.cells.as_ref().map_or(0, |cells| cells.classified(id))
    }

    pub(crate) fn prepare(&mut self, function: &otter_bytecode::Function) -> u64 {
        use otter_bytecode::Op;
        let mut closure = false;
        let mut slot = false;
        for instruction in function.code.iter() {
            closure |= instruction.op == Op::LoadClosureContext;
            slot |= matches!(
                instruction.op,
                Op::LoadContextSlot | Op::LoadContextSlotChecked
            );
            if closure && slot {
                break;
            }
        }
        self.classify(function.id, closure && slot)
    }

    pub(crate) fn classified(&self, id: u32) -> Option<u64> {
        let group = self.groups.get(&(id / GROUP))?;
        (group.classified & (1 << (id % GROUP)) != 0)
            .then(|| group.cells.as_ref().map_or(0, |cells| cells.classified(id)))
    }

    pub(crate) fn prepare_pending(&mut self, id: u32) -> u64 {
        self.classify(id, true)
    }

    pub(crate) fn observe(&mut self, id: u32, context: Value) {
        let Some(cells) = self.cells(id) else {
            return;
        };
        let cell = cells.cell(id);
        let previous = cell.load(Ordering::Relaxed);
        if previous == Value::undefined().to_bits() || previous == context.to_bits() {
            return;
        }
        if previous == Cells::UNSEEN && context.as_context().is_some() {
            cell.store(context.to_bits(), Ordering::Relaxed);
            return;
        }
        cell.store(Value::undefined().to_bits(), Ordering::Relaxed);
        if let Some(flags) = self.subscribers.remove(&id) {
            for flag in flags {
                flag.set();
            }
        }
    }

    pub(crate) fn single(&self, id: u32) -> Option<(u64, Value)> {
        self.cells(id)?.single(id)
    }

    pub(crate) fn subscribe(&mut self, id: u32, flag: &Arc<DependencyFlag>) {
        assert!(self.single(id).is_some(), "verified source context fact");
        self.subscribers
            .entry(id)
            .or_default()
            .push(Arc::clone(flag));
    }

    pub(crate) fn unsubscribe(&mut self, id: u32, flag: &Arc<DependencyFlag>) {
        if let Some(flags) = self.subscribers.get_mut(&id) {
            flags.retain(|candidate| !Arc::ptr_eq(candidate, flag));
            if flags.is_empty() {
                self.subscribers.remove(&id);
            }
        }
    }

    pub(crate) fn process_weak(
        &self,
        visitor: &mut dyn FnMut(otter_gc::raw::RawGc) -> Option<otter_gc::raw::RawGc>,
    ) {
        for (&index, group) in &self.groups {
            let Some(cells) = &group.cells else { continue };
            let mut remaining = group.tracked;
            while remaining != 0 {
                let id = index * GROUP + remaining.trailing_zeros();
                remaining &= remaining - 1;
                let Some((_, value)) = cells.single(id) else {
                    continue;
                };
                let raw = value.as_raw_gc().expect("single context is a GC value");
                if let Some(moved) = visitor(raw) {
                    cells.cell(id).store(
                        (value.to_bits() & !u64::from(u32::MAX)) | u64::from(moved.offset()),
                        Ordering::Relaxed,
                    );
                } else {
                    cells
                        .cell(id)
                        .store(Value::undefined().to_bits(), Ordering::Relaxed);
                    if let Some(flags) = self.subscribers.get(&id) {
                        for flag in flags {
                            flag.set();
                        }
                    }
                }
            }
        }
    }
}

impl crate::Interpreter {
    pub(crate) fn note_closure_context(
        &mut self,
        source: &crate::ExecutionContext,
        closure: crate::closure::JsClosure,
    ) {
        let function_id = closure.function_id();
        if self.prepare_closure_context(source, function_id) != 0 {
            self.jit_code_registry
                .closure_contexts
                .observe(function_id, closure.context(&self.gc_heap));
        }
    }

    pub(crate) fn prepare_closure_context(
        &mut self,
        source: &crate::ExecutionContext,
        function_id: u32,
    ) -> u64 {
        if let Some(cell) = self
            .jit_code_registry
            .closure_contexts
            .classified(function_id)
        {
            return cell;
        }
        let cell = if source.lazy_pending(function_id) {
            self.jit_code_registry
                .closure_contexts
                .prepare_pending(function_id)
        } else {
            let Ok(owner) = source.for_function(function_id) else {
                return 0;
            };
            let Some(function) = owner.function(function_id) else {
                return 0;
            };
            self.jit_code_registry.closure_contexts.prepare(function)
        };
        let group = function_id / GROUP;
        if cell != 0 && !self.closure_context_cells().0.contains_key(&group) {
            let cells = self.jit_code_registry.closure_contexts.groups[&group]
                .cells
                .as_ref()
                .expect("tracked group")
                .clone();
            self.closure_context_cells_mut().0.insert(group, cells);
        }
        cell
    }
}

#[cfg(test)]
#[path = "closure_contexts_tests.rs"]
mod tests;
