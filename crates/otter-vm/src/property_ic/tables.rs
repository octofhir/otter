//! Typed backing arrays for polymorphic and megamorphic property sites.
//!
//! # Contents
//! [Tables] publishes native addresses after taking ownership of each array.
//! [Owners] exists only after admission of the first backing array.
//!
//! # Invariants
//! The single VM writer initializes each box at most once. The first
//! allocation pays for the owners as part of the same reservation. Denial
//! publishes nothing and retains no new allocation. A native pointer is a
//! projection only. Rust readers acquire an owning cell and never decode it
//! from the projected address. Both arrays and their charges stay alive until
//! the site dies, including during concurrent compiler reads.
//!
//! # See also
//! [super::PropertyIcSlot] publishes the live count and terminal state.

#![forbid(unsafe_code)]

use super::{
    CacheAllocation, IcEntry, OverflowEntries, PropertyIcKind, ResourceAccount, SITE_CACHE_ENTRIES,
    SiteLoadCache, SiteLoadCacheEntry, SiteStoreCache,
};
use once_cell::race::OnceBox;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

type Bank<T> = OnceBox<CacheAllocation<T>>;

#[derive(Debug)]
enum Cache {
    Load(Bank<SiteLoadCache>),
    Store(Bank<SiteStoreCache>),
}

#[derive(Debug)]
struct Owners {
    overflow: Bank<OverflowEntries>,
    cache: Cache,
}

impl Owners {
    fn new(kind: PropertyIcKind) -> Self {
        Self {
            overflow: OnceBox::new(),
            cache: match kind {
                PropertyIcKind::Load => Cache::Load(OnceBox::new()),
                PropertyIcKind::Store => Cache::Store(OnceBox::new()),
            },
        }
    }
}

#[derive(Debug)]
pub(super) struct Tables(OnceBox<Owners>);

impl Tables {
    pub(super) const HEADER: usize = size_of::<Owners>();

    pub(super) const fn new() -> Self {
        Self(OnceBox::new())
    }

    #[inline]
    pub(super) fn overflow(&self) -> Option<&OverflowEntries> {
        Some(&self.0.get()?.overflow.get()?.entries)
    }

    #[cfg(test)]
    pub(super) fn side_bytes(&self) -> usize {
        let Some(owners) = self.0.get() else { return 0 };
        let bytes = |occupied: bool, size: usize| if occupied { size } else { 0 };
        Self::HEADER
            + bytes(
                owners.overflow.get().is_some(),
                size_of::<CacheAllocation<OverflowEntries>>(),
            )
            + match &owners.cache {
                Cache::Load(bank) => bytes(
                    bank.get().is_some(),
                    size_of::<CacheAllocation<SiteLoadCache>>(),
                ),
                Cache::Store(bank) => bytes(
                    bank.get().is_some(),
                    size_of::<CacheAllocation<SiteStoreCache>>(),
                ),
            }
    }

    pub(super) fn add_overflow(
        &self,
        kind: PropertyIcKind,
        account: Option<&ResourceAccount>,
        native: &AtomicPtr<()>,
    ) -> bool {
        self.publish(
            kind,
            account,
            native,
            std::array::from_fn(|_| IcEntry::new()),
            |owners| &owners.overflow,
        )
    }

    pub(super) fn add_cache(
        &self,
        kind: PropertyIcKind,
        account: Option<&ResourceAccount>,
        native: &AtomicPtr<()>,
    ) -> bool {
        match kind {
            PropertyIcKind::Load => self.publish(
                kind,
                account,
                native,
                [const {
                    SiteLoadCacheEntry {
                        shape_id: AtomicU64::new(0),
                        word: AtomicU64::new(0),
                    }
                }; SITE_CACHE_ENTRIES],
                |owners| match &owners.cache {
                    Cache::Load(bank) => bank,
                    Cache::Store(_) => unreachable!("immutable load site"),
                },
            ),
            PropertyIcKind::Store => self.publish(
                kind,
                account,
                native,
                [const { AtomicU64::new(0) }; SITE_CACHE_ENTRIES],
                |owners| match &owners.cache {
                    Cache::Store(bank) => bank,
                    Cache::Load(_) => unreachable!("immutable store site"),
                },
            ),
        }
    }

    fn publish<T>(
        &self,
        kind: PropertyIcKind,
        account: Option<&ResourceAccount>,
        native: &AtomicPtr<()>,
        entries: T,
        select: impl FnOnce(&Owners) -> &Bank<T>,
    ) -> bool {
        let extra = if self.0.get().is_none() {
            Self::HEADER
        } else {
            0
        };
        let Some(block) = CacheAllocation::allocate(entries, account, extra) else {
            return false;
        };
        let owners = self.0.get_or_init(|| Box::new(Owners::new(kind)));
        let bank = select(owners);
        assert!(bank.set(block).is_ok(), "one native table publication");
        let entries = &bank.get().expect("installed table").entries;
        native.store(
            std::ptr::from_ref(entries).cast_mut().cast(),
            Ordering::Release,
        );
        true
    }
}
