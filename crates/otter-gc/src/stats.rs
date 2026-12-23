//! Per-heap GC counters and per-type allocation breakdown.
//!
//! Allocation totals, collection pauses, and root/remembered-set work make
//! leaks and excessive collector work observable. Counters do not influence
//! collection policy. The runtime allocator updates a handful of integers per
//! cell; generated code updates none, and its bytes are derived from the
//! allocation buffers' progress. Collection counters are folded once per
//! collection.
//!
//! # Contents
//!
//! - [`GcStats`] — heap-wide aggregate.
//! - [`TypeStats`] — per-`type_tag` row.
//! - [`TYPE_TAG_COUNT`] — fixed table width (matches the trace
//!   table dispatch array).
//!
//! # Invariants
//!
//! - A row's `live_count` and `live_bytes` are exact after a full
//!   collection; between collections they grow with every runtime
//!   allocation of the type. Cells generated code carves join them at the
//!   next full collection.
//! - A row's `alloc_count_total` and `alloc_bytes_total` are monotone and
//!   count runtime allocations of the type.
//! - [`GcStats::alloc_bytes_total`] counts every allocated byte, generated
//!   code's included.
//!
//! # See also
//!
//! - [`crate::scavenger`] — per-cycle minor collection accounting.
//! - [`crate::heap`] — allocation and collection counter publication.

/// Number of distinct `type_tag` slots — matches
/// [`crate::trace::TraceTable`]. Keep in sync.
pub const TYPE_TAG_COUNT: usize = 256;

/// Per-`type_tag` row of the [`GcStats`] table.
#[derive(Debug, Default, Clone, Copy)]
pub struct TypeStats {
    /// Bytes occupied by live objects of this type after the
    /// most recent GC reconciliation.
    pub live_bytes: usize,
    /// Live objects of this type after the most recent GC reconciliation.
    pub live_count: u64,
    /// Runtime allocations of this type since the heap was created
    /// (monotone — never decremented).
    pub alloc_count_total: u64,
    /// Bytes of this type the runtime allocated since the heap was created
    /// (monotone — never decremented).
    pub alloc_bytes_total: u64,
}

impl TypeStats {
    /// Zeroed default value, usable in const contexts.
    pub const DEFAULT: Self = Self {
        live_bytes: 0,
        live_count: 0,
        alloc_count_total: 0,
        alloc_bytes_total: 0,
    };
}

/// Heap-wide allocation accounting plus a per-`type_tag`
/// breakdown.
///
/// Updated incrementally in [`crate::heap::GcHeap::alloc`] and
/// reconciled after every collection. Read via
/// [`crate::heap::GcHeap::gc_stats`].
#[derive(Clone)]
pub struct GcStats {
    /// Live object count after the most recent GC reconciliation.
    pub live_objects: usize,
    /// Live byte count after the most recent GC reconciliation
    /// (sum of object sizes).
    pub live_bytes: usize,
    /// Per-`type_tag` rows; index by [`crate::trace::SafeTraceable::TYPE_TAG`].
    pub by_type: [TypeStats; TYPE_TAG_COUNT],
    /// Total GC-cell bytes allocated since heap creation.
    pub alloc_bytes_total: u64,
    /// Wall-clock duration of the most recent full GC pause, in
    /// milliseconds. `0.0` until the first full GC fires.
    pub last_gc_pause_ms: f32,
    /// Cumulative full-GC pause time, in nanoseconds.
    pub full_pause_ns_total: u64,
    /// Bytes reclaimed by the most recent full GC sweep.
    pub last_gc_reclaimed_bytes: usize,
    /// Number of full GC cycles executed since the heap was
    /// created.
    pub gc_cycles: u64,
    /// Number of minor (young-gen scavenge) cycles executed since
    /// the heap was created.
    pub minor_gc_cycles: u64,
    /// Cumulative minor-GC pause time, in nanoseconds.
    pub minor_pause_ns_total: u64,
    /// Cumulative root slots visited across minor GCs, excluding heap tracing.
    pub minor_root_slots_scanned: u64,
    /// Largest number of root slots visited by one minor GC.
    pub minor_root_slots_peak: u64,
    /// Cumulative minor-GC slot updates, including relocation and weak-slot clearing.
    pub minor_slot_updates: u64,
    /// Cumulative remembered-set entries scanned across all minor GCs.
    pub minor_dirty_cards_scanned: u64,
    /// Cumulative old-space headers strided to re-derive edge owners. Holding
    /// the parent objects directly keeps this at zero; the counter exists to
    /// prove no per-page header walk remains.
    pub minor_old_headers_walked: u64,
    /// Cumulative remembered parents re-traced across all minor GCs.
    pub minor_objects_retraced: u64,
    /// Cumulative slots visited while tracing remembered parents and the
    /// children of freshly promoted bodies.
    pub minor_slots_scanned: u64,
}

impl Default for GcStats {
    fn default() -> Self {
        Self {
            live_objects: 0,
            live_bytes: 0,
            by_type: [TypeStats::DEFAULT; TYPE_TAG_COUNT],
            alloc_bytes_total: 0,
            last_gc_pause_ms: 0.0,
            full_pause_ns_total: 0,
            last_gc_reclaimed_bytes: 0,
            gc_cycles: 0,
            minor_gc_cycles: 0,
            minor_pause_ns_total: 0,
            minor_root_slots_scanned: 0,
            minor_root_slots_peak: 0,
            minor_slot_updates: 0,
            minor_dirty_cards_scanned: 0,
            minor_old_headers_walked: 0,
            minor_objects_retraced: 0,
            minor_slots_scanned: 0,
        }
    }
}

impl std::fmt::Debug for GcStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Emit only non-zero per-type rows so the dump stays
        // readable.
        let mut by_type = Vec::new();
        for (tag, row) in self.by_type.iter().enumerate() {
            if row.live_bytes != 0 || row.live_count != 0 || row.alloc_count_total != 0 {
                by_type.push((tag, *row));
            }
        }
        f.debug_struct("GcStats")
            .field("live_objects", &self.live_objects)
            .field("live_bytes", &self.live_bytes)
            .field("alloc_bytes_total", &self.alloc_bytes_total)
            .field("last_gc_pause_ms", &self.last_gc_pause_ms)
            .field("full_pause_ns_total", &self.full_pause_ns_total)
            .field("last_gc_reclaimed_bytes", &self.last_gc_reclaimed_bytes)
            .field("gc_cycles", &self.gc_cycles)
            .field("minor_gc_cycles", &self.minor_gc_cycles)
            .field("minor_pause_ns_total", &self.minor_pause_ns_total)
            .field("minor_root_slots_scanned", &self.minor_root_slots_scanned)
            .field("minor_root_slots_peak", &self.minor_root_slots_peak)
            .field("minor_slot_updates", &self.minor_slot_updates)
            .field("minor_dirty_cards_scanned", &self.minor_dirty_cards_scanned)
            .field("minor_old_headers_walked", &self.minor_old_headers_walked)
            .field("minor_objects_retraced", &self.minor_objects_retraced)
            .field("minor_slots_scanned", &self.minor_slots_scanned)
            .field("by_type_nonzero", &by_type)
            .finish()
    }
}

impl GcStats {
    /// Bump per-tag and aggregate counters for a fresh
    /// allocation of `size_bytes` under `type_tag`.
    ///
    /// Hot-path: `wrapping_add` rather than `saturating_add` —
    /// the counters are `u64` / `usize`, overflow is never
    /// reached in practice (≥ 1.8 × 10¹⁹ allocations) and the
    /// branch-free wrapping form is critical for the alloc fast
    /// path (see `bench_alloc_young_bump` in
    /// `crates/otter-gc/benches`).
    #[inline(always)]
    pub fn record_alloc(&mut self, type_tag: u8, size_bytes: usize) {
        self.live_objects = self.live_objects.wrapping_add(1);
        self.live_bytes = self.live_bytes.wrapping_add(size_bytes);
        self.alloc_bytes_total = self
            .alloc_bytes_total
            .wrapping_add(u64::try_from(size_bytes).unwrap_or(u64::MAX));
        // SAFETY of indexing: `type_tag` is a `u8`, range
        // `[0, 256)`; `by_type` has exactly 256 entries.
        let row = &mut self.by_type[type_tag as usize];
        row.live_bytes = row.live_bytes.wrapping_add(size_bytes);
        row.alloc_count_total = row.alloc_count_total.wrapping_add(1);
        row.alloc_bytes_total = row
            .alloc_bytes_total
            .wrapping_add(u64::try_from(size_bytes).unwrap_or(u64::MAX));
    }

    /// Fold one minor-GC scavenge result into the cumulative
    /// minor-GC counters. Called once per scavenge from
    /// [`crate::heap::GcHeap::collect_minor_with_roots`]; the
    /// per-cycle [`crate::scavenger::ScavengeStats`] snapshot is
    /// kept separately in `HeapStats::last_scavenge`.
    pub fn record_minor(&mut self, s: &crate::scavenger::ScavengeStats) {
        self.minor_gc_cycles = self.minor_gc_cycles.wrapping_add(1);
        self.minor_pause_ns_total = self.minor_pause_ns_total.wrapping_add(s.minor_pause_ns);
        self.minor_root_slots_scanned = self
            .minor_root_slots_scanned
            .wrapping_add(s.root_slots_scanned as u64);
        self.minor_root_slots_peak = self.minor_root_slots_peak.max(s.root_slots_scanned as u64);
        self.minor_slot_updates = self.minor_slot_updates.wrapping_add(s.slot_updates as u64);
        self.minor_dirty_cards_scanned = self
            .minor_dirty_cards_scanned
            .wrapping_add(s.dirty_cards_scanned as u64);
        self.minor_old_headers_walked = self
            .minor_old_headers_walked
            .wrapping_add(s.old_headers_walked as u64);
        self.minor_objects_retraced = self
            .minor_objects_retraced
            .wrapping_add(s.objects_retraced as u64);
        self.minor_slots_scanned = self
            .minor_slots_scanned
            .wrapping_add(s.slots_scanned as u64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_alloc_bumps_aggregate_and_per_type_rows() {
        let mut stats = GcStats::default();
        stats.record_alloc(7, 64);
        stats.record_alloc(7, 64);
        stats.record_alloc(9, 32);
        assert_eq!(stats.live_objects, 3);
        assert_eq!(stats.live_bytes, 64 + 64 + 32);
        assert_eq!(stats.by_type[7].live_bytes, 128);
        assert_eq!(stats.by_type[7].alloc_count_total, 2);
        assert_eq!(stats.by_type[7].alloc_bytes_total, 128);
        assert_eq!(stats.by_type[9].live_bytes, 32);
        assert_eq!(stats.by_type[9].alloc_count_total, 1);
        assert_eq!(stats.alloc_bytes_total, 64 + 64 + 32);
        assert_eq!(stats.by_type[0].alloc_count_total, 0);
    }

    #[test]
    fn debug_only_includes_nonzero_rows() {
        let mut stats = GcStats::default();
        stats.record_alloc(42, 16);
        let s = format!("{stats:?}");
        assert!(s.contains("live_objects: 1"));
        assert!(s.contains("by_type_nonzero"));
        // Tag 42 should appear; tag 0 should not.
        assert!(s.contains("42"));
    }
}
