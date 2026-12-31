//! Allocation-site survival feedback and pretenuring decisions.
//!
//! # Contents
//! - [`AllocationSites`] — the isolate's site records: per-site young cells
//!   created and found surviving since the last scavenge, and the decision.
//! - [`SiteRecord`] — one address-stable record generated code updates.
//! - [SiteDirectory] keeps the first group inline and grows higher ids on demand.
//! - [LocalFound] batches worker counts in compact pairs.
//! - [`PretenureDecision`] — the per-site placement state.
//!
//! # Invariants
//! - Site ids are dense, nonzero and at most `u16::MAX`; zero names no site.
//!   A young cell's header body bytes carry its site id until its first
//!   evacuation clears them, so each cell is found at most once.
//! - Records live in fixed chunks and never move: generated code may bake a
//!   record address for the heap's lifetime. Each record holds its own id.
//! - Registration initializes a whole chunk before publishing an id.
//!   Generated code updates created counts only on the mutator. Scavenger
//!   workers add survival counts atomically and join before digestion.
//! - A scavenge digests every record: a site that created at least
//!   [`MINIMUM_CREATED`] cells decides from its survival ratio, then all
//!   counters restart. Survival of at least [`PRETENURE_RATIO`] tenures the
//!   site once the nursery already reached its maximum size; below that the
//!   site waits as `MaybeTenure`. Lower survival never tenures.
//! - `Tenure` and `DontTenure` are final, and only they have bit 1 set:
//!   new allocations use that bit to stop tracking. Already installed young
//!   code may keep tagging births after `DontTenure`: digestion ignores final
//!   records and resets their counters, and evacuation still clears each tag.
//!
//! # See also
//! - [`crate::scavenger`] counts found cells and clears their site tags.
//! - [`crate::heap::GcHeap::allocation_sites_mut`] owns the table.

#![forbid(unsafe_code)]

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, Ordering};

/// Smallest number of cells created between scavenges that lets a site decide.
pub const MINIMUM_CREATED: u32 = 100;

/// Found/created ratio at or above which a site's cells are allocated old.
pub const PRETENURE_RATIO: f64 = 0.85;

/// Records per address-stable chunk.
const CHUNK: usize = 64;

/// Placement state of one allocation site.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PretenureDecision {
    /// Too little feedback yet; cells are tagged and counted.
    Undecided = 0,
    /// High survival seen before the nursery reached its maximum size.
    MaybeTenure = 1,
    /// Final: cells are allocated directly in old space.
    Tenure = 2,
    /// Final: cells are allocated young without tags.
    DontTenure = 3,
}

/// Bit that only the final decisions carry.
pub const DECIDED_BIT: u8 = 0b10;

impl PretenureDecision {
    fn from_byte(byte: u8) -> Self {
        match byte {
            1 => Self::MaybeTenure,
            2 => Self::Tenure,
            3 => Self::DontTenure,
            _ => Self::Undecided,
        }
    }

    /// Whether cells of this site are still tagged and counted.
    #[must_use]
    pub const fn tracks(self) -> bool {
        (self as u8) & DECIDED_BIT == 0
    }
}

/// One site's counters and decision, at a fixed address.
#[repr(C)]
#[derive(Debug, Default)]
pub struct SiteRecord {
    /// Young cells created since the last scavenge.
    created: AtomicU32,
    /// Of those, cells the last scavenge found alive.
    found: AtomicU32,
    /// [`PretenureDecision`] as a byte.
    decision: AtomicU8,
    /// This record's own site id, which code shared by many sites reads to
    /// tag a cell.
    pub id: u16,
}

/// Byte offset of [`SiteRecord::created`].
pub const SITE_CREATED_OFFSET: usize = std::mem::offset_of!(SiteRecord, created);
/// Byte offset of [`SiteRecord::decision`].
pub const SITE_DECISION_OFFSET: usize = std::mem::offset_of!(SiteRecord, decision);
/// Byte offset of [`SiteRecord::id`].
pub const SITE_ID_OFFSET: usize = std::mem::offset_of!(SiteRecord, id);

// Shared by machine code and the stopped collector on all supported targets.
const _: () = {
    assert!(SITE_CREATED_OFFSET == 0);
    assert!(SITE_DECISION_OFFSET == 8);
    assert!(SITE_ID_OFFSET == 10);
    assert!(std::mem::size_of::<SiteRecord>() == 12);
};

/// Entries in a worker's [`LocalFound`] cache.
const LOCAL_FOUND_SLOTS: usize = 64;

/// One scavenge worker's found counts, kept apart from the shared records:
/// every worker evacuating cells of one hot site would otherwise contend on
/// that record's cache line for each cell. An entry reaches the shared record
/// on eviction, before the local count overflows, or at [`Self::flush`].
pub(crate) struct LocalFound {
    entries: [(u16, u16); LOCAL_FOUND_SLOTS],
}

impl LocalFound {
    pub(crate) const fn new() -> Self {
        Self {
            entries: [(0, 0); LOCAL_FOUND_SLOTS],
        }
    }

    /// Count one cell of `site` found alive.
    #[inline]
    pub(crate) fn record(&mut self, site: u16, shared: &SiteDirectory) {
        let entry = &mut self.entries[usize::from(site) % LOCAL_FOUND_SLOTS];
        if entry.0 == site && entry.1 != u16::MAX {
            entry.1 += 1;
            return;
        }
        if entry.0 != 0 {
            shared.add_found(entry.0, u32::from(entry.1));
        }
        *entry = (site, 1);
    }

    /// Hand every count to the shared records, before the heap digests them.
    pub(crate) fn flush(&mut self, shared: &SiteDirectory) {
        for entry in &mut self.entries {
            if entry.0 != 0 {
                shared.add_found(entry.0, u32::from(entry.1));
                *entry = (0, 0);
            }
        }
    }
}

/// Each group indexes 2,048 ids. Only its populated chunks allocate records.
/// The hot first group shares the directory allocation.
const GROUP: usize = 32;
const GROUP_COUNT: usize = (u16::MAX as usize + 1).div_ceil(CHUNK * GROUP);
type SiteChunk = OnceLock<Box<[SiteRecord; CHUNK]>>;
type SiteGroup = [SiteChunk; GROUP];

/// Groups and chunks are initialized once and never relocated. Compiler
/// threads can retain this directory after the mutator has been dropped.
#[derive(Debug, Default)]
pub struct SiteDirectory {
    first: SiteGroup,
    rest: [OnceLock<Box<SiteGroup>>; GROUP_COUNT - 1],
    len: AtomicU16,
}

impl SiteDirectory {
    #[inline]
    fn chunk(&self, index: usize) -> &SiteChunk {
        if index < GROUP {
            &self.first[index]
        } else {
            &self.rest[index / GROUP - 1]
                .get()
                .expect("published site group")[index % GROUP]
        }
    }

    fn prepare_chunk(&self, index: usize) {
        if index >= GROUP {
            self.rest[index / GROUP - 1].get_or_init(Box::default);
        }
        self.chunk(index).get_or_init(|| {
            Box::new(std::array::from_fn(|slot| SiteRecord {
                id: (index * CHUNK + slot) as u16,
                ..SiteRecord::default()
            }))
        });
    }

    /// Whether `site` names a registered site.
    #[must_use]
    pub fn contains(&self, site: u16) -> bool {
        site != 0 && site <= self.len.load(Ordering::Acquire)
    }

    #[inline]
    fn lookup(&self, site: u16) -> Option<&SiteRecord> {
        if !self.contains(site) {
            return None;
        }
        Some(self.initialized_record(site))
    }

    #[inline]
    fn initialized_record(&self, site: u16) -> &SiteRecord {
        let index = usize::from(site);
        &self
            .chunk(index / CHUNK)
            .get()
            .expect("published site chunk")[index % CHUNK]
    }

    #[inline]
    fn record(&self, site: u16) -> &SiteRecord {
        self.lookup(site).expect("unregistered allocation site")
    }

    fn add_found(&self, site: u16, count: u32) {
        if let Some(record) = self.lookup(site) {
            record.found.fetch_add(count, Ordering::Relaxed);
        }
    }

    /// Address of a registered record, stable while this directory lives.
    #[must_use]
    pub fn record_address(&self, site: u16) -> u64 {
        std::ptr::from_ref(self.record(site)).expose_provenance() as u64
    }

    /// Current decision of a registered site.
    #[must_use]
    pub fn decision(&self, site: u16) -> PretenureDecision {
        PretenureDecision::from_byte(self.record(site).decision.load(Ordering::Relaxed))
    }
}

/// The isolate's allocation sites.
#[derive(Debug, Default)]
pub struct AllocationSites {
    directory: std::sync::Arc<SiteDirectory>,
}

impl AllocationSites {
    /// Register a new site; `0` once every id is taken.
    pub fn register(&mut self) -> u16 {
        let len = self.directory.len.load(Ordering::Relaxed);
        if len == u16::MAX {
            return 0;
        }
        let site = len + 1;
        // Dense ids guarantee all other registrations use a published chunk.
        if site == 1 || usize::from(site).is_multiple_of(CHUNK) {
            self.directory.prepare_chunk(usize::from(site) / CHUNK);
        }
        self.directory.len.store(site, Ordering::Release);
        site
    }

    /// The table every site lives in.
    #[must_use]
    pub fn directory_ref(&self) -> &SiteDirectory {
        &self.directory
    }

    /// The table every site lives in, for compiler threads.
    #[must_use]
    pub fn directory(&self) -> std::sync::Arc<SiteDirectory> {
        std::sync::Arc::clone(&self.directory)
    }

    /// Whether `site` names a registered site.
    #[must_use]
    pub fn contains(&self, site: u16) -> bool {
        self.directory.contains(site)
    }

    /// Address of `site`'s record, stable for the table's lifetime.
    #[must_use]
    pub fn record_address(&self, site: u16) -> u64 {
        self.directory.record_address(site)
    }

    /// Current decision of a registered site.
    #[must_use]
    pub fn decision(&self, site: u16) -> PretenureDecision {
        self.directory.decision(site)
    }

    fn len(&self) -> u16 {
        self.directory.len.load(Ordering::Relaxed)
    }

    /// Count one young cell created at a tracking site.
    #[inline]
    pub fn record_created(&mut self, site: u16) {
        // Only the mutator records births; no atomic read-modify-write needed.
        // Registration runs on this thread. Validate against its own count
        // without acquiring the cross-thread publication a second time.
        assert!(
            site.wrapping_sub(1) < self.len(),
            "unregistered allocation site"
        );
        let created = &self.directory.initialized_record(site).created;
        created.store(
            created.load(Ordering::Relaxed).saturating_add(1),
            Ordering::Relaxed,
        );
    }

    /// Count one tagged cell the current scavenge found alive.
    #[inline]
    pub fn record_found(&mut self, site: u16) {
        if let Some(record) = self.directory.lookup(site) {
            let found = &record.found;
            found.store(
                found.load(Ordering::Relaxed).saturating_add(1),
                Ordering::Relaxed,
            );
        }
    }

    /// Decide every site with enough feedback, then restart all counters.
    /// `nursery_at_maximum` reports whether this scavenge ran with the
    /// nursery at its largest size. Returns how many sites became final.
    pub fn digest(&mut self, nursery_at_maximum: bool) -> usize {
        let len = usize::from(self.len());
        if len == 0 {
            return 0;
        }
        let mut decided = 0;
        // Each published chunk is acquired once, not once per record.
        // Skip the sentinel at zero and the unpublished tail of the last chunk.
        for index in 0..=len / CHUNK {
            let chunk = self.directory.chunk(index);
            let start = usize::from(index == 0);
            let end = (len + 1 - index * CHUNK).min(CHUNK);
            for record in &chunk.get().expect("published site chunk")[start..end] {
                let created = record.created.load(Ordering::Relaxed);
                let found = record.found.load(Ordering::Relaxed);
                if created == 0 && found == 0 {
                    continue;
                }
                if created >= MINIMUM_CREATED
                    && PretenureDecision::from_byte(record.decision.load(Ordering::Relaxed))
                        .tracks()
                {
                    let ratio = f64::from(found) / f64::from(created);
                    let next = if ratio < PRETENURE_RATIO {
                        PretenureDecision::DontTenure
                    } else if nursery_at_maximum {
                        PretenureDecision::Tenure
                    } else {
                        PretenureDecision::MaybeTenure
                    };
                    decided += usize::from(!next.tracks());
                    record.decision.store(next as u8, Ordering::Relaxed);
                }
                record.created.store(0, Ordering::Relaxed);
                record.found.store(0, Ordering::Relaxed);
            }
        }
        decided
    }

    /// Install a decision for isolated fixtures; production decisions come
    /// only from [`Self::digest`].
    #[doc(hidden)]
    pub fn set_decision_for_test(&mut self, site: u16, decision: PretenureDecision) {
        self.directory
            .record(site)
            .decision
            .store(decision as u8, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_tracking_births_cannot_reconsider_a_final_young_decision() {
        let mut sites = AllocationSites::default();
        let site = sites.register();
        for _ in 0..MINIMUM_CREATED {
            sites.record_created(site);
        }
        assert_eq!(sites.digest(true), 1);
        assert_eq!(sites.decision(site), PretenureDecision::DontTenure);
        // Installed tracking generations still tag and count their young
        // births. Even total survival at maximum nursery size cannot change
        // the final placement, and each scavenge releases both counters.
        for _ in 0..3 {
            for _ in 0..MINIMUM_CREATED {
                sites.record_created(site);
                sites.record_found(site);
            }
            assert_eq!(sites.digest(true), 0);
            assert_eq!(sites.decision(site), PretenureDecision::DontTenure);
            assert_eq!(
                sites.directory.record(site).created.load(Ordering::Relaxed),
                0
            );
            assert_eq!(
                sites.directory.record(site).found.load(Ordering::Relaxed),
                0
            );
        }
    }

    #[test]
    fn records_stay_at_stable_addresses_across_growth() {
        let mut sites = AllocationSites::default();
        let first = sites.register();
        let address = sites.record_address(first);
        for _ in 0..1000 {
            sites.register();
        }
        assert_eq!(sites.record_address(first), address);
        assert_eq!(first, 1);
        assert_eq!(
            sites.directory.record(1001).id,
            1001,
            "a record holds its own id"
        );
        assert!(sites.contains(1001) && !sites.contains(1002) && !sites.contains(0));
    }

    #[test]
    fn groups_are_lazy_and_published_before_digest() {
        let mut sites = AllocationSites::default();
        let boundary = (CHUNK * GROUP) as u16;
        for id in 1..boundary {
            assert_eq!(sites.register(), id);
        }
        assert!(sites.directory.rest.iter().all(|slot| slot.get().is_none()));
        let address = sites.record_address(boundary - 1);
        assert_eq!(sites.register(), boundary);
        assert_eq!(sites.record_address(boundary - 1), address);
        assert_eq!(sites.directory.record(boundary).id, boundary);
        assert!(sites.directory.rest[1].get().is_none());
        for _ in 0..MINIMUM_CREATED {
            sites.record_created(boundary);
            sites.record_found(boundary);
        }
        assert_eq!(sites.digest(true), 1);
        assert_eq!(sites.decision(boundary), PretenureDecision::Tenure);
    }

    #[test]
    fn compact_worker_counts_flush_before_wrapping() {
        assert_eq!(size_of::<LocalFound>(), LOCAL_FOUND_SLOTS * 4);
        let mut sites = AllocationSites::default();
        let site = sites.register();
        let directory = sites.directory_ref();
        let mut worker = LocalFound::new();
        let total = u32::from(u16::MAX) * 2 + 1;
        for _ in 0..total {
            worker.record(site, directory);
        }
        worker.flush(directory);
        assert_eq!(directory.record(site).found.load(Ordering::Relaxed), total);
    }

    #[test]
    fn worker_counts_survive_cache_collisions_and_cross_chunk_flush() {
        let mut sites = AllocationSites::default();
        for _ in 0..=CHUNK {
            sites.register();
        }
        let first = 1;
        let other = CHUNK as u16 + 1;
        let directory = sites.directory_ref();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(move || {
                    let mut worker = LocalFound::new();
                    for _ in 0..100 {
                        worker.record(first, directory);
                        worker.record(other, directory);
                        worker.record(other, directory);
                    }
                    worker.flush(directory);
                    worker.flush(directory);
                });
            }
        });
        assert_eq!(directory.record(first).found.load(Ordering::Relaxed), 400);
        assert_eq!(directory.record(other).found.load(Ordering::Relaxed), 800);
    }

    #[test]
    fn compiler_directory_retains_published_records_after_owner_drop() {
        let mut sites = AllocationSites::default();
        let directory = sites.directory();
        let first = sites.register();
        let address = sites.record_address(first);
        let reader = std::thread::spawn(move || {
            assert_eq!(directory.record_address(first), address);
            directory
        });
        for _ in 0..CHUNK {
            sites.register();
        }
        drop(sites);
        let directory = reader.join().unwrap();
        assert_eq!(directory.record_address(first), address);
        assert_eq!(
            directory.decision(CHUNK as u16 + 1),
            PretenureDecision::Undecided
        );
    }

    #[test]
    #[should_panic(expected = "unregistered allocation site")]
    fn unpublished_record_in_initialized_chunk_has_no_address() {
        let mut sites = AllocationSites::default();
        sites.register();
        let _ = sites.record_address(2);
    }

    #[test]
    fn digest_visits_only_registered_records_across_chunk_boundaries() {
        let mut sites = AllocationSites::default();
        assert_eq!(sites.digest(true), 0);
        for id in 1..=CHUNK as u16 + 1 {
            let site = sites.register();
            if id >= CHUNK as u16 - 1 {
                for _ in 0..MINIMUM_CREATED {
                    sites.record_created(site);
                    sites.record_found(site);
                }
                assert_eq!(sites.digest(true), 1);
                assert_eq!(sites.decision(site), PretenureDecision::Tenure);
            }
        }
        assert_eq!(sites.digest(true), 0);
    }

    #[test]
    #[should_panic(expected = "unregistered allocation site")]
    fn sentinel_cannot_record_a_birth_even_when_directory_is_full() {
        let mut sites = AllocationSites::default();
        for _ in 0..u16::MAX {
            sites.register();
        }
        sites.record_created(0);
    }

    #[test]
    fn digest_decides_from_survival_and_restarts_counters() {
        let mut sites = AllocationSites::default();
        let [low, high, early, few] = [(); 4].map(|()| sites.register());
        for (site, created, found) in [
            (low, 200, 100),
            (high, 200, 180),
            (early, 200, 199),
            (few, 99, 99),
        ] {
            for _ in 0..created {
                sites.record_created(site);
            }
            for _ in 0..found {
                sites.record_found(site);
            }
        }
        // `early` reaches the threshold while the nursery still grows.
        assert_eq!(sites.digest(false), 1);
        assert_eq!(sites.decision(low), PretenureDecision::DontTenure);
        assert_eq!(sites.decision(high), PretenureDecision::MaybeTenure);
        assert_eq!(sites.decision(early), PretenureDecision::MaybeTenure);
        assert_eq!(sites.decision(few), PretenureDecision::Undecided);
        assert!((1..=4).all(
            |site| sites.directory.record(site).created.load(Ordering::Relaxed) == 0
                && sites.directory.record(site).found.load(Ordering::Relaxed) == 0
        ));
        for _ in 0..100 {
            sites.record_created(high);
            sites.record_found(high);
            sites.record_created(low);
        }
        assert_eq!(sites.digest(true), 1);
        assert_eq!(sites.decision(high), PretenureDecision::Tenure);
        assert_eq!(sites.decision(low), PretenureDecision::DontTenure, "final");
    }

    #[test]
    fn only_final_decisions_carry_the_decided_bit() {
        for (decision, tracks) in [
            (PretenureDecision::Undecided, true),
            (PretenureDecision::MaybeTenure, true),
            (PretenureDecision::Tenure, false),
            (PretenureDecision::DontTenure, false),
        ] {
            assert_eq!(decision.tracks(), tracks);
            assert_eq!((decision as u8) & DECIDED_BIT == 0, tracks);
        }
        assert_eq!(SITE_CREATED_OFFSET, 0);
        assert_eq!(SITE_DECISION_OFFSET, 8);
    }

    #[test]
    fn site_ids_saturate_without_reuse() {
        let mut sites = AllocationSites::default();
        for _ in 1..u16::MAX {
            sites.register();
        }
        assert_eq!(sites.register(), u16::MAX);
        assert_eq!(sites.register(), 0);
        sites.record_found(0);
    }
}
