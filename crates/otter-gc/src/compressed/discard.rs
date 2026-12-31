//! Return unused physical pages without changing cage addresses.
//!
//! # Contents
//! - [PoolWord] records free and aging cohorts for 64 cage pages.
//! - [Vacancy] binds each remap to swept storage or a locked pool run.
//! - At collection entry a large pool sheds its high-address surplus first.
//! - [unused_ranges] rounds vacant payloads inward to host page boundaries.
//!
//! # Invariants
//! Pooled runs never include page zero or a page owned by a heap. Reuse
//! clears both cohort bits before the page is returned. The free-run map
//! independently verifies each pooled discard. A swept payload
//! excludes all live bytes, including the preceding filler header.
//!
//! # See also
//! [super::Cage] owns the page allocation lock and free runs.

#![forbid(unsafe_code)]

use super::{Cage, PAGE_SIZE, RETAINED_PAGE_WINDOW, reservation::Reservation};
use std::{ops::Range, time::Instant};

// A burst can fill the pool long before the next timed aging pass.
// Leave room for another 32 MiB of churn before trimming it again.
const HOT_PAGES: u32 = (32 * 1024 * 1024 / PAGE_SIZE) as u32;
const TRIM_THRESHOLD: u32 = 2 * HOT_PAGES;

/// Only whole host pages can be replaced. Both published and isolated
/// reservations start on a GC page boundary, so round offsets in the
/// reservation, without converting pointers to integers.
#[derive(Clone, Copy)]
struct HostPage(usize);

impl HostPage {
    fn query() -> Option<Self> {
        #[cfg(unix)]
        {
            let size = pagealloc::page_size();
            (size.is_power_of_two() && PAGE_SIZE.is_multiple_of(size)).then_some(Self(size))
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    fn interior(self, bytes: Range<usize>) -> Option<Range<usize>> {
        let mask = self.0 - 1;
        let first = bytes.start.checked_add(mask)? & !mask;
        let last = bytes.end & !mask;
        (first < last).then_some(first..last)
    }
}

#[cfg(test)]
pub(crate) fn system_page_size() -> Option<usize> {
    HostPage::query().map(|page| page.0)
}

/// Only the free-run check and the sweep can authorize a clear.
pub(super) struct VacantPages<'a>(&'a mut Reservation, Range<usize>);

impl<'a> VacantPages<'a> {
    pub(super) fn into_parts(self) -> (&'a mut Reservation, Range<usize>) {
        (self.0, self.1)
    }
}

/// Keep the reservation locked or the swept page pinned through the syscall.
/// The byte interval is relative to the corresponding reservation.
enum Vacancy<'a> {
    Pooled(&'a mut Cage, Range<usize>),
    Swept(crate::space::VacantPayload<'a>),
}

impl Vacancy<'_> {
    fn release(self, granule: HostPage) -> usize {
        match self {
            Self::Pooled(cage, bytes) => {
                let limit = cage.reservation.size_bytes();
                assert!(bytes.start >= PAGE_SIZE && !bytes.is_empty() && bytes.end <= limit);
                let page = (bytes.start / PAGE_SIZE) as u32;
                assert!(
                    cage.free_run_containing(page)
                        .is_some_and(|run| bytes.end <= run.end as usize * PAGE_SIZE),
                    "discard crosses an owned page"
                );
                granule
                    .interior(bytes)
                    .map_or(0, |range| VacantPages(&mut cage.reservation, range).clear())
            }
            Self::Swept(payload) => {
                let Some(range) = granule.interior(payload.cage_bytes()) else {
                    return 0;
                };
                // Resolve only complete pages. Never advance the sweep iterator
                // under the cage lock or hold it across a fragmented heap.
                let mut guard = super::CAGE_GUARD.lock().expect("cage mutex poisoned");
                let cage = guard.as_mut().expect("swept page without a cage");
                VacantPages(&mut cage.reservation, range).clear()
            }
        }
    }
}

/// Discard the complete host pages within each joined sweep vacancy.
pub(crate) fn unused_ranges<'p, I: Iterator<Item = crate::space::VacantPayload<'p>>>(
    ranges: impl FnOnce(usize) -> I,
) -> usize {
    let Some(granule) = HostPage::query() else {
        return 0;
    };
    ranges(granule.0)
        .map(|range| Vacancy::Swept(range).release(granule))
        .sum()
}

#[derive(Clone, Copy, Default)]
pub(super) struct PoolWord {
    retained: u64,
    aging: u64,
}

impl PoolWord {
    fn eligible<const AGED_ONLY: bool>(self) -> u64 {
        if AGED_ONLY {
            self.retained & self.aging
        } else {
            self.retained
        }
    }
}

/// Visit one mask per intersecting word. A run ending on a word
/// boundary must retain every bit of the final word.
fn masks(start: u32, count: u32) -> impl Iterator<Item = (usize, u64)> {
    let end = start + count;
    (start / 64..end.div_ceil(64)).map(move |word| {
        let first = start.saturating_sub(word * 64);
        let last = (end - word * 64).min(64);
        (
            word as usize,
            (u64::MAX << first) & (u64::MAX >> (64 - last)),
        )
    })
}

impl Cage {
    pub(super) fn first_retained(&self) -> Option<u32> {
        self.next_released::<false>(0)
    }

    pub(super) fn claim_retained(&mut self, start: u32, count: u32) {
        if self.retained_count == 0 {
            return;
        }
        for (index, mask) in masks(start, count) {
            let bits = &mut self.retained[index];
            self.retained_count -= (bits.retained & mask).count_ones();
            bits.retained &= !mask;
            bits.aging &= !mask;
        }
        if self.retained_count == 0 {
            self.next_aging = None;
        }
    }

    /// Publish ownership and retention together while the allocator is locked.
    pub(super) fn release_run(&mut self, start: u32, count: u32) {
        assert!(
            start > 0 && start < self.next_fresh && count > 0 && count <= self.next_fresh - start
        );
        self.merge_free_run(start, count);
        for (index, mask) in masks(start, count) {
            let bits = &mut self.retained[index];
            debug_assert_eq!(bits.retained & mask, 0);
            bits.retained |= mask;
        }
        self.retained_count += count;
    }

    pub(super) fn age_retained(&mut self, now: Instant) {
        if self.retained_count == 0 {
            return;
        }
        if self.retained_count > TRIM_THRESHOLD
            && let Some(size) = HostPage::query()
        {
            let first = self.after_hot_pages();
            self.release_from::<false>(first, Some(size));
        }
        let Some(due) = self.next_aging else {
            self.next_aging = Some(now + RETAINED_PAGE_WINDOW);
            return;
        };
        if now < due {
            return;
        }
        self.release_retained::<true>();
        for bits in &mut self.retained {
            bits.aging = bits.retained;
        }
        self.next_aging = (self.retained_count != 0).then(|| now + RETAINED_PAGE_WINDOW);
    }

    pub(super) fn next_released<const AGED_ONLY: bool>(&self, from: u32) -> Option<u32> {
        if self.retained_count == 0 {
            return None;
        }
        let mut mask = u64::MAX << (from % 64);
        for (word, entry) in self.retained.iter().enumerate().skip(from as usize / 64) {
            let bits = entry.eligible::<AGED_ONLY>() & mask;
            if bits != 0 {
                return Some(word as u32 * 64 + bits.trailing_zeros());
            }
            mask = u64::MAX;
        }
        None
    }

    /// Single-page allocation prefers low addresses. Count only retained
    /// bits toward that reserve, even when active heaps split the free runs.
    fn after_hot_pages(&self) -> u32 {
        let mut keep = HOT_PAGES;
        for (index, word) in self.retained.iter().enumerate() {
            let mut bits = word.retained;
            let n = bits.count_ones();
            if keep >= n {
                keep -= n;
                continue;
            }
            for _ in 0..keep {
                bits &= bits - 1;
            }
            return index as u32 * 64 + bits.trailing_zeros();
        }
        unreachable!("retained count exceeds reserve")
    }

    /// Whole adjacent words coalesce into one OS operation. On supported
    /// hosts only a successful remap clears the retained bits.
    pub(super) fn release_retained<const AGED_ONLY: bool>(&mut self) {
        if self.retained_count == 0 {
            return;
        }
        self.release_from::<AGED_ONLY>(0, HostPage::query());
    }

    fn release_from<const AGED_ONLY: bool>(&mut self, mut index: u32, granule: Option<HostPage>) {
        while let Some(start) = self.next_released::<AGED_ONLY>(index) {
            let mut end = start;
            while let Some(word) = self.retained.get(end as usize / 64) {
                let shift = end % 64;
                let n = (word.eligible::<AGED_ONLY>() >> shift).trailing_ones();
                end += n;
                if n < 64 - shift {
                    break;
                }
            }
            let bytes = start as usize * PAGE_SIZE..end as usize * PAGE_SIZE;
            // On a failed remap leave the pages hot and eligible for retry.
            // Hosts without discard support just expire their reuse preference.
            if granule.is_none_or(|size| Vacancy::Pooled(self, bytes).release(size) != 0) {
                self.claim_retained(start, end - start);
            }
            index = end;
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn partial_discard_preserves_canaries_and_stays_writable() {
        let granule = HostPage::query().unwrap();
        let size = granule.0;
        let mut cage = Cage::from_reservation(Reservation::for_pool_test(2));
        assert_eq!(cage.take_run(1), Some(1));
        cage.reservation.test_page(1).fill(0xa5);
        cage.release_run(1, 1);
        let bytes = PAGE_SIZE + 1..2 * PAGE_SIZE - 1;
        let discarded = Vacancy::Pooled(&mut cage, bytes).release(granule);
        let page = cage.reservation.test_page(1);
        let inside = size..PAGE_SIZE - size;
        assert_eq!(discarded, inside.len());
        assert!(page[..inside.start].iter().all(|&b| b == 0xa5));
        assert!(page[inside.end..].iter().all(|&b| b == 0xa5));
        assert!(page[inside.clone()].iter().all(|&b| b == 0));
        page[inside.clone()].fill(0x5a);
        assert!(page[inside].iter().all(|&b| b == 0x5a));
    }

    #[test]
    fn last_host_page_can_be_released_and_reused_in_place() {
        let granule = HostPage::query().unwrap();
        let mut cage = Cage::from_reservation(Reservation::for_pool_test(3));
        assert_eq!(cage.take_run(2), Some(1));
        let base = cage.reservation.base_ptr();
        let last = PAGE_SIZE - granule.0;
        for value in [1, 2] {
            cage.reservation.test_page(2).fill(value);
            cage.release_run(2, 1);
            let end = 3 * PAGE_SIZE;
            let short = end - granule.0 + 1..end;
            assert_eq!(Vacancy::Pooled(&mut cage, short).release(granule), 0);
            let whole = end - granule.0..end;
            assert_eq!(
                Vacancy::Pooled(&mut cage, whole).release(granule),
                granule.0
            );
            assert_eq!(cage.take_run(1), Some(2));
            assert_eq!(cage.reservation.base_ptr(), base);
            let page = cage.reservation.test_page(2);
            assert!(page[..last].iter().all(|&b| b == value));
            assert!(page[last..].iter().all(|&b| b == 0));
        }
    }

    #[test]
    #[should_panic(expected = "discard crosses an owned page")]
    fn stale_retention_bits_cannot_discard_a_reused_page() {
        let mut cage = Cage::from_reservation(Reservation::for_pool_test(4));
        assert_eq!(cage.take_run(3), Some(1));
        cage.release_run(2, 2);
        assert_eq!(cage.take_run(1), Some(2));
        cage.release_run(1, 1);
        // Bridge two free runs across a page that has returned to a heap.
        cage.retained[0].retained |= 1 << 2;
        cage.retained_count += 1;
        cage.release_retained::<false>();
    }

    #[test]
    fn burst_trims_only_surplus_and_preserves_aging_of_the_reserve() {
        let mut cage = Cage::new((TRIM_THRESHOLD as usize + 8) * PAGE_SIZE).unwrap();
        assert_eq!(cage.take_run(TRIM_THRESHOLD + 7), Some(1));
        cage.release_run(1, 61);
        cage.release_run(68, TRIM_THRESHOLD - 61);
        let now = Instant::now();
        cage.age_retained(now);
        assert_eq!(cage.retained_count, TRIM_THRESHOLD);
        cage.age_retained(now + RETAINED_PAGE_WINDOW);
        cage.release_run(TRIM_THRESHOLD + 7, 1);
        cage.age_retained(now + RETAINED_PAGE_WINDOW);
        assert_eq!(cage.retained_count, HOT_PAGES);
        assert_eq!(cage.next_released::<false>(62), Some(68));
        assert_eq!(
            cage.next_released::<false>(HOT_PAGES + 6),
            Some(HOT_PAGES + 6)
        );
        assert_eq!(cage.next_released::<false>(HOT_PAGES + 7), None);
        cage.age_retained(now + RETAINED_PAGE_WINDOW * 2);
        assert_eq!(cage.retained_count, 0);
    }
}
