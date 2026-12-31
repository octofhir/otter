//! Make room for new native bodies in a long-running isolate.
//!
//! # Contents
//! - A watermark on the existing isolate budget, checked only on publication.
//! - Reclaim superseded Template bodies before removing current entries.
//!
//! # Invariants
//! Selection never changes the host budget or admission checks. A fallback
//! is expendable only while the function dispatches to its Graph body.
//! Unlink through the ordinary invalidation path. Permanent entry cells
//! remain charged. Only physical retirement releases bytes.
//!
//! # See also
//! - [`super::JitCodeRegistry::retire_unreferenced`] checks outstanding owners
//!   and leases after the interpreter has dropped its cache references.

use super::JitCodeRegistry;
use crate::{native_abi::CodeEntryCell, tier_policy::JIT_CODE_RESOURCE_LIMIT_BYTES};

impl JitCodeRegistry {
    /// Keep one sixteenth of the usable budget for pending installs. Scale
    /// both watermarks with the budget left after permanent cells, so a
    /// growing tombstone set cannot trigger a sweep on every small install.
    pub(crate) fn pressure_batch_bytes(&self) -> Option<u64> {
        let permanent = self.entry_cells.len() as u64 * size_of::<CodeEntryCell>() as u64;
        let usable = JIT_CODE_RESOURCE_LIMIT_BYTES.saturating_sub(permanent);
        let free = JIT_CODE_RESOURCE_LIMIT_BYTES.saturating_sub(self.retained_bytes);
        (free <= usable / 16 && self.installed.len() > 1).then_some(usable / 8)
    }

    /// Give up dormant fallbacks before disrupting a working call target.
    /// Use the newest generation id for age within each class. This keeps
    /// selection deterministic without a clock or a write on generated calls.
    pub(crate) fn unlink_pressure_batch(
        &mut self,
        target_bytes: u64,
        protected: impl Fn(u32) -> bool,
    ) -> Vec<u32> {
        let mut candidates = Vec::with_capacity(self.installed.len());
        for (&fid, &[template, graph]) in &self.installed {
            if protected(fid) || self.retraining.contains(&fid) {
                continue;
            }
            let ids = [template, graph];
            if ids.iter().any(|id| {
                self.entry_cells
                    .get(id)
                    .is_some_and(|entry| entry.cell.active_count() != 0)
            }) {
                continue;
            }
            let newest = template.max(graph);
            if template != 0
                && graph != 0
                && self
                    .published_function_entry(fid)
                    .is_some_and(|(_, current)| current.code_object_id == graph)
            {
                candidates.push((false, newest, [template, 0]));
                candidates.push((true, newest, [0, graph]));
            } else {
                candidates.push((true, newest, ids));
            }
        }
        candidates.sort_unstable_by_key(|&(displaces_entry, newest, _)| (displaces_entry, newest));
        let mut victims = Vec::new();
        let mut bytes = 0u64;
        let codes = self.published.codes();
        for (_, _, ids) in candidates {
            if bytes >= target_bytes {
                break;
            }
            for id in ids.into_iter().filter(|&id| id != 0) {
                bytes += codes[&id].generated_code_lease.amount();
                victims.push(id);
            }
        }
        drop(codes);
        self.invalidate_code_objects(victims)
    }
}
