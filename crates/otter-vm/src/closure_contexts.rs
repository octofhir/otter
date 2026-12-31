//! Monotone source-function context identity for closure specialization.
//!
//! # Contents
//! - [`ClosureContexts`] owns permanent cells and generation subscriptions.
//! - A single group lookup for source classification, birth and first publication.
//! - A live mask for weak collector-rewritten first-context words.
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
//! - The mutator owns both masks. Only single-context cells participate in
//!   weak tracing. Background readers see atomic words at stable addresses.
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
    live: std::cell::Cell<u64>,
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

    /// Classify once. Only the first eligible source publishes its group
    /// to background readers. The environment is read after any allocation
    /// and only for sites that can still acquire or lose a single context.
    fn record(
        &mut self,
        id: u32,
        eligible: impl FnOnce() -> Option<bool>,
        birth: impl FnOnce() -> Option<Value>,
    ) -> Option<Arc<Cells>> {
        let group = self.groups.entry(id / GROUP).or_default();
        let bit = 1u64 << (id % GROUP);
        let mut publish = None;
        if group.classified & bit == 0 {
            let track = eligible()?;
            group.classified |= bit;
            if !track {
                return None;
            }
            let cells = group.cells.get_or_insert_with(|| {
                let cells = Arc::new(Cells(std::array::from_fn(|_| {
                    AtomicU64::new(Value::UNDEFINED.to_bits())
                })));
                publish = Some(Arc::clone(&cells));
                cells
            });
            cells.cell(id).store(Cells::UNSEEN, Ordering::Relaxed);
        }
        let cell = group.cells.as_ref()?.cell(id);
        let previous = cell.load(Ordering::Relaxed);
        if previous == Value::UNDEFINED.to_bits() {
            return publish;
        }
        let Some(context) = birth() else {
            return publish;
        };
        if previous == context.to_bits() {
            return publish;
        }
        if previous == Cells::UNSEEN && context.as_context().is_some() {
            cell.store(context.to_bits(), Ordering::Relaxed);
            group.live.set(group.live.get() | bit);
        } else {
            cell.store(Value::UNDEFINED.to_bits(), Ordering::Relaxed);
            group.live.set(group.live.get() & !bit);
            if let Some(flags) = self.subscribers.remove(&id) {
                for flag in flags {
                    flag.set();
                }
            }
        }
        publish
    }

    #[cfg(test)]
    pub(crate) fn seed_context_for_test(&mut self, id: u32, context: Value) {
        self.record(id, || Some(true), || Some(context));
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
            let mut remaining = group.live.get();
            while remaining != 0 {
                let id = index * GROUP + remaining.trailing_zeros();
                remaining &= remaining - 1;
                let (_, value) = cells
                    .single(id)
                    .expect("live bit names one observed context");
                let raw = value.as_raw_gc().expect("single context is a GC value");
                if let Some(moved) = visitor(raw) {
                    cells.cell(id).store(
                        (value.to_bits() & !u64::from(u32::MAX)) | u64::from(moved.offset()),
                        Ordering::Relaxed,
                    );
                } else {
                    group.live.set(group.live.get() & !(1u64 << (id % GROUP)));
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

fn eligible(source: &crate::ExecutionContext, id: u32) -> Option<bool> {
    use otter_bytecode::Op;
    if source.lazy_pending(id) {
        return Some(true);
    }
    let owner = source.for_function(id).ok()?;
    let function = owner.function(id)?;
    let (mut closure, mut slot) = (false, false);
    for instruction in function.code.iter() {
        closure |= instruction.op == Op::LoadClosureContext;
        slot |= matches!(
            instruction.op,
            Op::LoadContextSlot | Op::LoadContextSlotChecked
        );
        if closure && slot {
            return Some(true);
        }
    }
    Some(false)
}

impl crate::Interpreter {
    pub(crate) fn note_closure_context(
        &mut self,
        source: &crate::ExecutionContext,
        closure: crate::closure::JsClosure,
    ) {
        self.record_closure_context(source, closure.function_id(), Some(closure));
    }

    pub(crate) fn prepare_closure_context(
        &mut self,
        source: &crate::ExecutionContext,
        function_id: u32,
    ) {
        self.record_closure_context(source, function_id, None);
    }

    fn record_closure_context(
        &mut self,
        source: &crate::ExecutionContext,
        id: u32,
        closure: Option<crate::closure::JsClosure>,
    ) {
        let publication = self.jit_code_registry.closure_contexts_mut().record(
            id,
            || eligible(source, id),
            || closure.map(|value| value.context(&self.gc_heap)),
        );
        if let Some(cells) = publication {
            let previous = self.closure_context_cells_mut().0.insert(id / GROUP, cells);
            debug_assert!(previous.is_none());
        }
    }
}

#[cfg(test)]
#[path = "closure_contexts_tests.rs"]
mod tests;
