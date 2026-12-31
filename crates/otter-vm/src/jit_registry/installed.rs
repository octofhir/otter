//! Collector publication of installed generations and closure observations.
//!
//! # Contents
//! - [InstalledRoots] shares one table with the mutator and heap.
//! - [SafepointTable] binds frame recipes to their exact retained generation.
//!
//! # Invariants
//! Installation and physical retirement are the only membership changes.
//! Unlinked mappings still own their proofs. No registry mutation spans a
//! collection, and a frame walk borrows the table once without cloning code.
//! Only generations with value cells take part in nursery and weak walks.
//!
//! # See also
//! - [super::JitCodeRegistry] controls publication, entry and retirement.
//! - [crate::jit_roots::CompilationRoot] defines the proof ordering.

#![forbid(unsafe_code)]

use super::{JitCodeRegistry, RegisteredCode};
use crate::VmError;
use crate::closure_contexts::ClosureContexts;
use crate::jit_roots::CompilationRoot;
use crate::native_abi::{Frame, NO_SAFEPOINT, SafepointRecord};
use otter_gc::{RootSet, RootTrace, raw::RawGc};
use std::cell::{Ref, RefCell, RefMut};
use std::rc::Rc;

type Generations = rustc_hash::FxHashMap<u64, RegisteredCode>;

#[derive(Default)]
pub(crate) struct SafepointTable {
    codes: Generations,
    with_values: usize,
}

#[derive(Default)]
struct Publication {
    table: RefCell<SafepointTable>,
    contexts: RefCell<ClosureContexts>,
}

#[derive(Default, Clone)]
pub(crate) struct InstalledRoots(Rc<Publication>);

impl InstalledRoots {
    #[inline]
    pub(super) fn codes(&self) -> Ref<'_, Generations> {
        Ref::map(self.0.table.borrow(), |table| &table.codes)
    }

    #[inline]
    pub(super) fn table_mut(&self) -> RefMut<'_, SafepointTable> {
        self.0.table.borrow_mut()
    }

    #[inline]
    pub(super) fn contexts_mut(&self) -> RefMut<'_, ClosureContexts> {
        self.0.contexts.borrow_mut()
    }

    pub(crate) fn with_safepoints<R>(&self, visit: impl FnOnce(&SafepointTable) -> R) -> R {
        visit(&self.0.table.borrow())
    }

    pub(crate) fn trace_roots(&self, visitor: &mut RootTrace<'_>) {
        let table = self.0.table.borrow();
        if visitor.root_set() == RootSet::Young {
            table.for_each_value(|root| root.trace(visitor));
        } else {
            for registered in table.codes.values() {
                for root in &registered.roots {
                    root.trace(visitor);
                }
            }
        }
    }

    pub(crate) fn process_weak(&self, resolve: &mut dyn FnMut(RawGc) -> Option<RawGc>) {
        self.0.contexts.borrow().process_weak(resolve);
        self.0
            .table
            .borrow()
            .for_each_value(|root| root.process_weak(resolve));
    }
}

impl SafepointTable {
    pub(super) fn insert(&mut self, id: u64, registered: RegisteredCode) {
        let values = registered.has_values;
        let old = self.codes.insert(id, registered);
        assert!(old.is_none(), "generation ids are unique");
        self.with_values += usize::from(values);
    }

    pub(super) fn remove(&mut self, id: &u64) -> Option<RegisteredCode> {
        let removed = self.codes.remove(id)?;
        self.with_values -= usize::from(removed.has_values);
        Some(removed)
    }

    pub(super) fn len(&self) -> usize {
        self.codes.len()
    }

    pub(super) fn get(&self, id: &u64) -> Option<&RegisteredCode> {
        self.codes.get(id)
    }

    #[inline]
    pub(super) fn get_mut(&mut self, id: &u64) -> Option<&mut RegisteredCode> {
        self.codes.get_mut(id)
    }

    fn for_each_value(&self, mut visit: impl FnMut(&CompilationRoot)) {
        if self.with_values == 0 {
            return;
        }
        for registered in self.codes.values().filter(|code| code.has_values) {
            for root in CompilationRoot::value_cells(&registered.roots) {
                visit(root);
            }
        }
    }

    fn record(&self, frame: &Frame, return_pc: u64) -> Option<&SafepointRecord> {
        let code = self
            .codes
            .get(&u64::from(frame.code_object_id))?
            .code
            .as_ref();
        if code.metadata().code_block_id != frame.header.function_id {
            return None;
        }
        if return_pc != 0 {
            return crate::native_abi::return_pc_record(code, return_pc);
        }
        let record = code.safepoint_record(frame.call_site)?;
        (record.id == frame.call_site).then_some(record)
    }

    pub(crate) fn anchored_safepoint(
        &self,
        frame: &Frame,
        anchor: u64,
    ) -> Result<Option<&SafepointRecord>, VmError> {
        if anchor == 0 && frame.call_site == NO_SAFEPOINT {
            return Ok(None);
        }
        self.record(frame, anchor)
            .map(Some)
            .ok_or(VmError::InvalidOperand)
    }
}

impl JitCodeRegistry {
    pub(crate) fn installed_roots(&self) -> InstalledRoots {
        self.published.clone()
    }

    pub(crate) fn closure_contexts(&self) -> Ref<'_, ClosureContexts> {
        self.published.0.contexts.borrow()
    }

    pub(crate) fn closure_contexts_mut(&mut self) -> RefMut<'_, ClosureContexts> {
        self.published.contexts_mut()
    }

    pub(crate) fn anchored_safepoint(
        &self,
        frame: &Frame,
        anchor: u64,
    ) -> Result<Option<Ref<'_, SafepointRecord>>, VmError> {
        if anchor == 0 && frame.call_site == NO_SAFEPOINT {
            return Ok(None);
        }
        Ref::filter_map(self.published.0.table.borrow(), |table| {
            table.record(frame, anchor)
        })
        .map(Some)
        .map_err(|_| VmError::InvalidOperand)
    }
}
