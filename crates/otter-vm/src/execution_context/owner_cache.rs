//! Source lookup for published activations.
//!
//! # Contents
//! - [Interpreter::entry_function] borrows a local source or resolves its owning chunk.
//! - [OwnerCache] keeps a bounded index of foreign chunks in the current code space.
//!
//! # Invariants
//! - Only the executable table admits and retains a function body.
//! - An active foreign context holds its own payload through nested execution.
//!   Replacement, forwarding and eviction only drop the cache's reference.
//! - An unrelated code space never consults or populates the resident index.
//!
//! # See also
//! - [ExecutionContext::for_function] for lookup outside the resident cache.

#![forbid(unsafe_code)]

use super::{ChunkPayload, ExecutionContext, ResolvedFunction};
use crate::{Interpreter, VmError};
use std::borrow::Cow;
use std::sync::Arc;

struct Entry {
    id: u32,
    base: u32,
    local: u32,
    payload: Arc<ChunkPayload>,
}

#[derive(Default)]
pub(crate) struct OwnerCache {
    entries: Box<[Option<Entry>]>,
}

impl OwnerCache {
    const SIZE: usize = 1024;

    fn slot(&self, id: u32) -> Option<&Entry> {
        self.entries
            .get(id as usize % Self::SIZE)?
            .as_ref()
            .filter(|entry| entry.id == id)
    }

    fn insert(&mut self, id: u32, entry: &ResolvedFunction<'_>) {
        if self.entries.is_empty() {
            self.entries = std::iter::repeat_with(|| None).take(Self::SIZE).collect();
        }
        self.entries[id as usize % Self::SIZE] = Some(Entry {
            id,
            base: entry.owner.function_base,
            local: entry.local,
            payload: Arc::clone(&entry.owner.payload),
        });
    }

    /// A newer occupant of the same slot stays usable.
    pub(crate) fn forget(&mut self, id: u32) {
        if self.slot(id).is_some() {
            self.entries[id as usize % Self::SIZE] = None;
        }
    }
}

impl std::fmt::Debug for OwnerCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnerCache")
            .field("entries", &self.entries.iter().flatten().count())
            .finish()
    }
}

impl Interpreter {
    /// Both caches use ids from the isolate's current code space.
    pub(crate) fn clear_source_owners(&mut self) {
        self.owner_cache.get_mut().entries.fill_with(|| None);
        self.caller_source_cache.set(None);
    }

    /// Resolve a function within its admitted namespace. A standalone restored
    /// activation may have the same numeric id as an unrelated resident body.
    pub(crate) fn entry_function<'a>(
        &self,
        admitted: Option<&'a ExecutionContext>,
        id: u32,
    ) -> Result<ResolvedFunction<'a>, VmError> {
        let space = self.code_space();
        let target = if let Some(context) = admitted {
            let target = match context.local_entry(id) {
                Ok(entry) => return Ok(entry),
                Err(target) => target,
            };
            if !Arc::ptr_eq(context.space(), space) {
                return ExecutionContext::resolve_in(context.space(), id, target)
                    .map_err(|_| VmError::InvalidOperand);
            }
            target
        } else {
            id
        };
        if let Some(entry) = self.owner_cache.borrow().slot(id) {
            return Ok(ResolvedFunction {
                id,
                owner: Cow::Owned(ExecutionContext::from_chunk_payload(
                    Arc::clone(&entry.payload),
                    entry.base,
                    Arc::clone(space),
                )),
                local: entry.local,
            });
        }
        let entry =
            ExecutionContext::resolve_in(space, id, target).map_err(|_| VmError::InvalidOperand)?;
        self.owner_cache.borrow_mut().insert(id, &entry);
        Ok(entry)
    }

    pub(crate) fn entry_owner<'a>(
        &self,
        admitted: Option<&'a ExecutionContext>,
        id: u32,
    ) -> Result<Cow<'a, ExecutionContext>, VmError> {
        self.entry_function(admitted, id).map(|entry| entry.owner)
    }

    /// An escaping job requires ownership even on a local hit.
    pub(crate) fn function_context(
        &self,
        admitted: Option<&ExecutionContext>,
        id: u32,
    ) -> Result<ExecutionContext, VmError> {
        self.entry_owner(admitted, id).map(Cow::into_owned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otter_bytecode::{BytecodeModule, Instruction, Op};

    fn module() -> BytecodeModule {
        super::super::tests::module_with(
            vec![Instruction {
                pc: 0,
                op: Op::ReturnUndefined,
                operands: Vec::new(),
            }],
            Vec::new(),
            1,
        )
    }

    #[test]
    fn colliding_entries_keep_only_leased_owners_and_drop_on_last_use() {
        let mut vm = Interpreter::new().unwrap();
        let mut functions = module();
        let first = functions.functions[0].clone();
        for id in 1..=OwnerCache::SIZE as u32 {
            let mut sibling = first.clone();
            sibling.id = id;
            functions.functions.push(sibling);
        }
        let chunk = vm.link_module(functions, Default::default()).unwrap();
        let id = chunk.function_base();
        let collision = id + OwnerCache::SIZE as u32;
        let local = vm.entry_owner(Some(&chunk), id).unwrap();
        assert!(std::ptr::eq(&*local, &chunk));
        assert!(vm.owner_cache.borrow().entries.is_empty());
        let active = vm.entry_owner(None, id).unwrap();
        let body = active.exec_function(id).unwrap();
        let users = Arc::strong_count(&active.payload);
        let other = vm.entry_function(None, collision).unwrap();
        assert_eq!(other.source().id, collision);
        assert_eq!(
            vm.entry_function(None, collision)
                .unwrap()
                .body()
                .unwrap()
                .unwrap()
                .id,
            collision
        );
        vm.owner_cache.borrow_mut().forget(id);
        assert!(vm.owner_cache.borrow().slot(collision).is_some());
        assert!(vm.owner_cache.borrow().slot(id).is_none());
        drop(other);
        assert_eq!(Arc::strong_count(&active.payload), users);
        let refill = vm.entry_owner(None, id).unwrap();
        assert!(std::ptr::eq(body, refill.exec_function(id).unwrap()));
        drop(refill);
        vm.clear_source_owners();
        assert_eq!(body.id, id);
        assert_eq!(Arc::strong_count(&active.payload), users - 1);
    }

    #[test]
    fn reused_id_after_space_change_cannot_rebind_a_live_source() {
        let mut vm = Interpreter::new().unwrap();
        let a = ExecutionContext::from_module(module(), Default::default()).unwrap();
        let b = ExecutionContext::from_module(module(), Default::default()).unwrap();
        let id = a.function_base();
        assert_eq!(id, b.function_base());
        vm.adopt_code_space(a.space());
        let active = vm.entry_owner(None, id).unwrap();
        let first = active.exec_function(id).unwrap();
        let standalone = vm.entry_owner(Some(&b), id).unwrap();
        assert!(Arc::ptr_eq(standalone.space(), b.space()));
        assert!(!std::ptr::eq(first, standalone.exec_function(id).unwrap()));
        assert!(Arc::ptr_eq(
            &vm.entry_owner(None, id).unwrap().payload,
            &active.payload
        ));
        vm.caller_source_cache.set(Some((12, 48, id)));
        vm.adopt_code_space(b.space());
        assert!(vm.caller_source_cache.get().is_none());
        assert!(vm.owner_cache.borrow().slot(id).is_none());
        let replacement = vm.entry_owner(None, id).unwrap();
        assert!(!std::ptr::eq(first, replacement.exec_function(id).unwrap()));
        assert!(Arc::ptr_eq(active.space(), a.space()));
        assert!(Arc::ptr_eq(replacement.space(), b.space()));
    }
}
