//! 8-byte GC object header.
//!
//! Every GC-managed allocation in the cage starts with a
//! [`GcHeader`]. The header is 8 bytes — a u8 type tag, an atomic
//! u8 flag byte (mark color, young flag, forwarded flag, pinned
//! flag, swept flag, remembered flag, scavenger copying flag), a young
//! cell's u16 allocation
//! site, and an atomic u32
//! size — chosen to fit in a single cache-line fetch alongside the
//! object's first field.
//!
//! # Contents
//!
//! - [`GcHeader`] — the fixed 8-byte prefix on every allocation.
//! - [GcHeader::into_trimmed_word] moves a private slab header into one word.
//! - [GcHeader::write_image] preserves cell geometry without collector state.
//! - [`MarkColor`] — tri-color marker state (White / Gray / Black).
//! - [`HEADER_SIZE`] — `size_of::<GcHeader>()` (== 8).
//!
//! # Invariants
//!
//! - `size_of::<GcHeader>() == 8` (static assertion).
//! - `align_of::<GcHeader>() <= 8` so it fits at the start of a
//!   cell-aligned allocation.
//! - `flags` is `AtomicU8`: scavenger threads claim cells through it,
//!   and the marker and mutator race on mark transitions.
//! - A forwarded nursery header retains its exact extent in the low
//!   18 size bits. The other 14 bits and the retired allocation site
//!   encode the destination and promotion flag. No payload access is
//!   needed after the winner initializes the destination.
//! - Scavenger threads claim a young cell by setting the forwarded and
//!   copying bits in one compare-and-swap of the flag byte; the claimer
//!   copies the cell, writes the forwarding offset and clears the copying
//!   bit with release ordering. Any other thread reads the offset only after
//!   an acquire load sees the copying bit clear.
//! - Old and large cells are never forwarded, so they reuse the copying bit
//!   as a layout lock: the concurrent marker holds it while it reads a body
//!   whose pointer words the mutator may rewrite in place, and the mutator
//!   holds it for that rewrite while a marking cycle runs.
//!
//! # See also
//!
//! - [`crate::barrier`] (write barriers) and [`crate::scavenger`]
//!   (forwarding + mark transitions).

#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, Ordering};

mod evacuation;
pub(crate) use evacuation::{Evacuated, ForwardingClaim};

const MARK_COLOR_MASK: u8 = 0b0000_0011;

/// The mark-color bits within the [`GcHeader`] flag byte: zero for white.
/// Compiled code's insertion barrier sends only a white old child to the
/// runtime.
pub const MARK_COLOR_BITS: u8 = MARK_COLOR_MASK;
const FLAG_YOUNG: u8 = 0b0000_0100;

/// Byte offset of the [`GcHeader`] flag byte from the header base. The
/// generational write barrier emitted in compiled code reads this byte to test
/// the young flag without a Rust call.
pub const HEADER_FLAGS_BYTE_OFFSET: usize = 1;

/// Byte offset of the `u32` cell size (header included) inside a header,
/// read by generated code that publishes a cell it sized itself.
pub const HEADER_SIZE_BYTES_OFFSET: usize = 4;

/// Byte offset of the two header bytes after the flags. A young cell
/// carries its allocation site id there (little-endian, zero for none); its
/// first evacuation counts it. The copy holds zero and the evacuated
/// source reuses these bits for the forwarding address.
pub const HEADER_BODY_BYTES_OFFSET: usize = 2;

/// The young-generation flag bit within the [`GcHeader`] flag byte
/// ([`HEADER_FLAGS_BYTE_OFFSET`]). Exposed so the JIT can emit an inline
/// generational write barrier (`flags & GENERATION_YOUNG_FLAG`).
pub const GENERATION_YOUNG_FLAG: u8 = FLAG_YOUNG;
const FLAG_FORWARDED: u8 = 0b0000_1000;
const FLAG_PINNED: u8 = 0b0001_0000;
/// A sweep worker or stopped collector has claimed this body. No observer
/// may visit it again. After terminal cleanup its prefix becomes a filler.
/// Plain cells may retain the flag until the entire dead run is capped.
const FLAG_SWEPT: u8 = 0b0010_0000;

/// Set on an old/large parent once it has been recorded in the per-isolate
/// remembered set after an old→young store. This is the dedup bit for the
/// object-granular remembered set: the barrier pushes a parent into the store
/// buffer at most once between scavenges, and the scavenge that consumes the
/// buffer clears the bit before re-tracing so a parent that still holds an
/// old→young edge after evacuation is re-pushed. Outside the mark-color mask,
/// so it survives [`GcHeader::clear_mark`].
const FLAG_REMEMBERED: u8 = 0b0100_0000;

/// The remembered-set dedup bit within the [`GcHeader`] flag byte
/// ([`HEADER_FLAGS_BYTE_OFFSET`]). Exposed as a frozen constant so the future
/// JIT can lower the generational barrier as `load parent.flags; test
/// REMEMBERED_FLAG; if old ∧ young-child ∧ ¬remembered → cold-call push`.
pub const REMEMBERED_FLAG: u8 = FLAG_REMEMBERED;

// Frozen flag-byte assignment. The inline generational barrier the optimizing
// tier will emit tests the young and remembered bits at a fixed mask, and the
// flag byte sits at a fixed offset in the header, so pin every bit. A reorder
// or overlap is a compile error rather than a barrier that tests the wrong bit.
const _: () = assert!(MARK_COLOR_MASK == 0b0000_0011);
const _: () = assert!(FLAG_YOUNG == 0b0000_0100);
const _: () = assert!(FLAG_FORWARDED == 0b0000_1000);
const _: () = assert!(FLAG_PINNED == 0b0001_0000);
const _: () = assert!(FLAG_SWEPT == 0b0010_0000);
const _: () = assert!(FLAG_REMEMBERED == 0b0100_0000);
const _: () = assert!(HEADER_FLAGS_BYTE_OFFSET == 1);
// Each flag is a single distinct bit, none overlapping another or the 2-bit
// mark-color field — so a flag mutation never disturbs the color and vice
// versa. The OR of all five single-bit flags equals their sum iff they are
// pairwise disjoint.
const _: () = assert!(
    FLAG_YOUNG + FLAG_FORWARDED + FLAG_PINNED + FLAG_SWEPT + FLAG_REMEMBERED
        == (FLAG_YOUNG | FLAG_FORWARDED | FLAG_PINNED | FLAG_SWEPT | FLAG_REMEMBERED)
);
const _: () = assert!(
    (FLAG_YOUNG | FLAG_FORWARDED | FLAG_PINNED | FLAG_SWEPT | FLAG_REMEMBERED) & MARK_COLOR_MASK
        == 0
);
// `clear_mark` clears only the color field, so the swept and remembered bits
// survive it — load-bearing for idempotent sweep and for a remembered parent
// staying recorded across an old-gen mark reset.
const _: () = assert!(FLAG_SWEPT & MARK_COLOR_MASK == 0);
const _: () = assert!(FLAG_REMEMBERED & MARK_COLOR_MASK == 0);
/// Set together with the forwarded bit while one scavenger thread copies a
/// claimed young cell: its forwarding offset is not written yet. Never set
/// outside a scavenge.
const FLAG_COPYING: u8 = 0b1000_0000;
/// The same bit on an old or large cell, which is never forwarded: held
/// while one thread reads or rewrites a body whose pointer words change in
/// place (see [`GcHeader::lock_layout`]).
const FLAG_LAYOUT_LOCKED: u8 = FLAG_COPYING;
const _: () = assert!(
    (MARK_COLOR_MASK
        | FLAG_YOUNG
        | FLAG_FORWARDED
        | FLAG_PINNED
        | FLAG_SWEPT
        | FLAG_REMEMBERED
        | FLAG_COPYING)
        == 0b1111_1111
);
const _: () = assert!(FLAG_COPYING & (MARK_COLOR_MASK | FLAG_REMEMBERED | FLAG_FORWARDED) == 0);

/// Tri-color marker state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MarkColor {
    /// Unvisited; presumed dead unless proven reachable.
    White = 0,
    /// In the worklist; children not yet scanned.
    Gray = 1,
    /// Fully scanned; all children are gray or black.
    Black = 2,
    /// Visited once this cycle, then changed by the mutator through a store
    /// the barrier did not see: it waits for a second visit, which does not
    /// count its bytes again.
    Regray = 3,
}

/// 8-byte GC object header at the start of every cage allocation.
#[repr(C)]
pub struct GcHeader {
    type_tag: u8,
    flags: AtomicU8,
    site: AtomicU16,
    size_bytes: AtomicU32,
}

const _: () = assert!(std::mem::offset_of!(GcHeader, site) == HEADER_BODY_BYTES_OFFSET);

const _: () = assert!(std::mem::offset_of!(GcHeader, size_bytes) == HEADER_SIZE_BYTES_OFFSET);

/// Type tag reserved for free-space fillers in old-space pages. A filler
/// header keeps the page's linear object walk intact over reclaimed
/// ranges; it is never traced, never dropped, and never registered in the
/// trace table.
pub const FREE_TAG: u8 = u8::MAX;

impl GcHeader {
    /// Consume a private slab header when the first bank word is removed.
    /// Preserve all flags and the allocation site, including on young slabs.
    /// The target slot may contain padding and must never be read first.
    #[inline]
    pub(crate) fn into_trimmed_word(self) -> u64 {
        let [lo, hi] = self.site.into_inner().to_ne_bytes();
        let size = self.size_bytes.into_inner() - HEADER_SIZE as u32;
        let [a, b, c, d] = size.to_ne_bytes();
        u64::from_ne_bytes([self.type_tag, self.flags.into_inner(), lo, hi, a, b, c, d])
    }

    /// Encode one tenured cell prefix in the executable's native layout.
    /// A new heap owns its own mark cycle, layout locks and remembered set.
    /// Only the pin survives. Dead cells retain their extent as fillers and
    /// must never grant access to a retired payload.
    #[must_use = "only a live image header permits copying the body"]
    pub(crate) fn write_image(&self, dst: &mut [u8]) -> bool {
        let header = &mut dst[..HEADER_SIZE];
        let flags = self.flags.load(Ordering::Relaxed);
        let live = self.type_tag != FREE_TAG && flags & (FLAG_SWEPT | FLAG_FORWARDED) == 0;
        header[0] = if live { self.type_tag } else { FREE_TAG };
        header[HEADER_FLAGS_BYTE_OFFSET] = if live { flags & FLAG_PINNED } else { 0 };
        header[HEADER_BODY_BYTES_OFFSET..HEADER_SIZE_BYTES_OFFSET].fill(0);
        header[HEADER_SIZE_BYTES_OFFSET..].copy_from_slice(&self.size_bytes().to_ne_bytes());
        live
    }

    /// Build a free-space filler header covering `size_bytes` (header
    /// included). Old-generation, white, no flags: the sweeper treats it
    /// as reclaimable space and the marker can never reach it.
    #[inline]
    pub const fn new_free(size_bytes: u32) -> Self {
        Self {
            type_tag: FREE_TAG,
            flags: AtomicU8::new(0),
            site: AtomicU16::new(0),
            size_bytes: AtomicU32::new(size_bytes),
        }
    }

    /// Build a fresh old-generation header with the given type tag
    /// and total allocation size (header + payload).
    #[inline]
    pub const fn new(type_tag: u8, size_bytes: u32) -> Self {
        Self {
            type_tag,
            flags: AtomicU8::new(0),
            site: AtomicU16::new(0),
            size_bytes: AtomicU32::new(size_bytes),
        }
    }

    /// Build a fresh young-generation header.
    #[inline]
    pub const fn new_young(type_tag: u8, size_bytes: u32) -> Self {
        Self {
            type_tag,
            flags: AtomicU8::new(FLAG_YOUNG),
            site: AtomicU16::new(0),
            size_bytes: AtomicU32::new(size_bytes),
        }
    }

    /// Build a fresh young-generation header tagged with an allocation site.
    #[inline]
    pub const fn new_young_at_site(type_tag: u8, size_bytes: u32, site: u16) -> Self {
        Self {
            type_tag,
            flags: AtomicU8::new(FLAG_YOUNG),
            site: AtomicU16::new(site.to_le()),
            size_bytes: AtomicU32::new(size_bytes),
        }
    }

    /// Allocation site a young cell was tagged with; zero for none.
    #[inline]
    pub fn allocation_site(&self) -> u16 {
        u16::from_le(self.site.load(Ordering::Relaxed))
    }

    /// Build a fresh young-generation header marked black, used by
    /// the black-allocation path while a marking cycle is in
    /// progress (a freshly published object is never traced this cycle).
    #[inline]
    pub const fn new_young_black(type_tag: u8, size_bytes: u32) -> Self {
        Self {
            type_tag,
            flags: AtomicU8::new(FLAG_YOUNG | (MarkColor::Black as u8)),
            site: AtomicU16::new(0),
            size_bytes: AtomicU32::new(size_bytes),
        }
    }

    /// Returns the object type tag (index into the trace table).
    #[inline]
    pub const fn type_tag(&self) -> u8 {
        self.type_tag
    }

    /// Fresh allocations and the winner of in-place promotion own site
    /// updates. Other workers may still hold shared references to the header.
    #[inline]
    pub(crate) fn set_allocation_site(&self, site: u16) {
        self.site.store(site.to_le(), Ordering::Relaxed);
    }

    /// The allocator owns cell geometry. The LAB cursor or the stopped
    /// heap publishes the initialized extent, independently of flag reads.
    #[inline]
    pub(crate) fn set_size_bytes(&self, size: u32) {
        debug_assert!(size as usize >= HEADER_SIZE);
        self.size_bytes.store(size, Ordering::Relaxed);
    }

    /// Geometry while a live payload borrow excludes evacuation. Read the
    /// original size directly, even for a multi-page region. Page walkers
    /// that may encounter forwarding words must use [Self::size_bytes].
    #[inline(always)]
    pub(crate) fn pinned_tail_bytes<T>(&self) -> Option<usize> {
        let total = self.size_bytes.load(Ordering::Relaxed) as usize;
        total.checked_sub(size_of::<crate::page::Prefix<T>>())
    }

    /// Returns the payload size (total minus the header).
    #[inline]
    pub fn payload_size(&self) -> u32 {
        self.size_bytes().saturating_sub(HEADER_SIZE as u32)
    }

    /// Flag snapshot for stop-the-world verification diagnostics.
    pub(crate) fn diagnostic_flags(&self) -> u8 {
        self.flags.load(Ordering::Relaxed)
    }

    /// Returns the current mark color.
    #[inline]
    pub fn mark_color(&self) -> MarkColor {
        match self.flags.load(Ordering::Acquire) & MARK_COLOR_MASK {
            0 => MarkColor::White,
            1 => MarkColor::Gray,
            2 => MarkColor::Black,
            _ => MarkColor::Regray,
        }
    }

    /// Atomically set the mark color preserving the other flags.
    #[inline]
    pub fn set_mark_color(&self, color: MarkColor) {
        let mut current = self.flags.load(Ordering::Relaxed);
        loop {
            let new = (current & !MARK_COLOR_MASK) | (color as u8);
            match self.flags.compare_exchange_weak(
                current,
                new,
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }

    /// Paint a white old header gray; `false` when it was already gray or
    /// black. Of several threads shading one header, exactly one wins.
    #[inline]
    pub(crate) fn try_shade_old(&self) -> bool {
        let mut current = self.flags.load(Ordering::Relaxed);
        loop {
            if current & (FLAG_YOUNG | MARK_COLOR_MASK) != MarkColor::White as u8 {
                return false;
            }
            match self.flags.compare_exchange_weak(
                current,
                current | MarkColor::Gray as u8,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    /// Claim a gray or re-grayed header for its visit by painting it black
    /// first, so a mutator store racing the visit finds it black and re-grays
    /// it. `Some(true)` for its first visit this cycle, `Some(false)` for a
    /// re-gray's, `None` when it is not waiting for a visit.
    #[inline]
    pub fn try_begin_visit(&self) -> Option<bool> {
        let mut current = self.flags.load(Ordering::Relaxed);
        loop {
            // Gray and Regray share the pending bit. The black bit records
            // whether this cycle has already accounted for the cell.
            const PENDING: u8 = MarkColor::Gray as u8;
            const COUNTED: u8 = MarkColor::Black as u8;
            const { assert!(MarkColor::Regray as u8 == PENDING | COUNTED) };
            if current & PENDING == 0 {
                return None;
            }
            let first = current & COUNTED == 0;
            match self.flags.compare_exchange_weak(
                current,
                (current & !MARK_COLOR_MASK) | MarkColor::Black as u8,
                Ordering::SeqCst,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(first),
                Err(actual) => current = actual,
            }
        }
    }

    /// Paint a black header re-gray; `false` when it was not black.
    #[inline]
    pub fn try_regray(&self) -> bool {
        let mut current = self.flags.load(Ordering::Relaxed);
        loop {
            if current & MARK_COLOR_MASK != MarkColor::Black as u8 {
                return false;
            }
            match self.flags.compare_exchange_weak(
                current,
                current | MarkColor::Regray as u8,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    /// Take the layout lock of an old or large cell, waiting while another
    /// thread holds it. Acquire the previous rewrite and publish all
    /// changes on scope exit, including unwinding from a callback.
    #[inline]
    pub(crate) fn with_layout_lock<R>(&self, f: impl FnOnce() -> R) -> R {
        struct Unlock<'a>(&'a AtomicU8);
        impl Drop for Unlock<'_> {
            fn drop(&mut self) {
                self.0.fetch_and(!FLAG_LAYOUT_LOCKED, Ordering::Release);
            }
        }
        debug_assert!(!self.is_young());
        loop {
            let current = self.flags.load(Ordering::Relaxed);
            if current & FLAG_LAYOUT_LOCKED == 0
                && self
                    .flags
                    .compare_exchange_weak(
                        current,
                        current | FLAG_LAYOUT_LOCKED,
                        Ordering::Acquire,
                        Ordering::Relaxed,
                    )
                    .is_ok()
            {
                let _unlock = Unlock(&self.flags);
                return f();
            }
            std::hint::spin_loop();
        }
    }

    /// Returns true iff the mark color is gray or black.
    #[inline]
    pub fn is_marked(&self) -> bool {
        self.flags.load(Ordering::Acquire) & MARK_COLOR_MASK != 0
    }

    /// Reset the mark color to white. Used at the end of a sweep
    /// or to prepare for a new mark phase.
    #[inline]
    pub fn clear_mark(&self) {
        self.flags.fetch_and(!MARK_COLOR_MASK, Ordering::Release);
    }

    /// True iff the object lives in young generation.
    #[inline]
    pub fn is_young(&self) -> bool {
        self.flags.load(Ordering::Relaxed) & FLAG_YOUNG != 0
    }

    /// True iff the object lives in old generation (the dual of
    /// [`Self::is_young`]).
    #[inline]
    pub fn is_old(&self) -> bool {
        !self.is_young()
    }

    /// Promote the object to old gen (clears the young flag).
    #[inline]
    pub fn promote_to_old(&self) {
        self.flags.fetch_and(!FLAG_YOUNG, Ordering::Relaxed);
    }

    /// Clear the young flag; `true` for the one caller that cleared it,
    /// `false` when the cell was already old.
    #[inline]
    pub fn try_promote_in_place(&self) -> bool {
        self.flags.fetch_and(!FLAG_YOUNG, Ordering::AcqRel) & FLAG_YOUNG != 0
    }

    /// Set the young flag.
    #[inline]
    pub fn set_young(&self) {
        self.flags.fetch_or(FLAG_YOUNG, Ordering::Relaxed);
    }

    /// True iff the object has been forwarded by the scavenger.
    /// An acquire load observes a fully published destination header.
    #[inline]
    pub fn is_forwarded(&self) -> bool {
        self.flags.load(Ordering::Acquire) & (FLAG_FORWARDED | FLAG_COPYING) == FLAG_FORWARDED
    }

    /// Mutator reads cannot overlap evacuation. A layout lock alone on
    /// an old cell is valid, but no reader may use a forwarded or swept body.
    #[inline]
    pub(crate) fn payload_is_current(&self) -> bool {
        // The mutator or read guard already pins live cells. This test
        // consumes neither a forwarding address nor data from the sweeper.
        self.flags.load(Ordering::Relaxed) & (FLAG_FORWARDED | FLAG_SWEPT) == 0
    }

    /// Read both decisions for an old-space sweep from the same flag byte.
    /// Marking has finished. Flag updates still use atomic read-modify-write
    /// because a concurrent mutator can remember a surviving parent.
    #[inline]
    pub(crate) fn sweep_status(&self) -> (bool, bool) {
        let flags = self.flags.load(Ordering::Acquire);
        (flags & MARK_COLOR_MASK != 0, flags & FLAG_SWEPT != 0)
    }

    /// True once reclamation has been claimed, including hooks pending
    /// on the mutator. Guards against a second destruction on a later
    /// sweep (see [`FLAG_SWEPT`]).
    #[inline]
    pub fn is_swept(&self) -> bool {
        self.flags.load(Ordering::Acquire) & FLAG_SWEPT != 0
    }

    /// [`Self::is_swept`] once no sweep runs beside the caller: a pause that
    /// completed the sweep already ordered its writes before the read.
    #[inline]
    pub(crate) fn is_swept_settled(&self) -> bool {
        self.flags.load(Ordering::Relaxed) & FLAG_SWEPT != 0
    }

    /// Claim this object before invoking its reclamation hooks.
    #[inline]
    pub fn set_swept(&self) {
        self.flags.fetch_or(FLAG_SWEPT, Ordering::Release);
    }

    /// True iff this old/large parent is currently recorded in the
    /// remembered set (see [`FLAG_REMEMBERED`]). Drives the barrier's
    /// dedup: a parent already in the set is not pushed again.
    ///
    /// The remembered bit orders nothing: the mutator owns it between
    /// collections, and a scavenge's workers own the parents they trace,
    /// each side separated from the other by the pause.
    #[inline]
    pub fn is_remembered(&self) -> bool {
        self.flags.load(Ordering::Relaxed) & FLAG_REMEMBERED != 0
    }

    /// Test both generational barrier conditions in one snapshot. The
    /// mutator owns both bits between collections.
    #[inline]
    pub(crate) fn needs_remembering(&self) -> bool {
        self.flags.load(Ordering::Relaxed) & (FLAG_YOUNG | FLAG_REMEMBERED) == 0
    }

    /// Record that this parent is now in the remembered set.
    #[inline]
    pub fn set_remembered(&self) {
        self.flags.fetch_or(FLAG_REMEMBERED, Ordering::Relaxed);
    }

    /// Clear the remembered bit. Called by the scavenge that consumes the
    /// store buffer, before re-tracing, so a parent that still holds an
    /// old→young edge after evacuation is re-pushed for the next scavenge.
    #[inline]
    pub fn clear_remembered(&self) {
        self.flags.fetch_and(!FLAG_REMEMBERED, Ordering::Relaxed);
    }

    /// Returns true iff the object is pinned (future compactor
    /// opt-out; not used by the Phase-1 scavenger which doesn't
    /// reorder old-gen).
    #[inline]
    pub fn is_pinned(&self) -> bool {
        self.flags.load(Ordering::Relaxed) & FLAG_PINNED != 0
    }
}

/// Size of [`GcHeader`] in bytes (== 8).
pub const HEADER_SIZE: usize = std::mem::size_of::<GcHeader>();

const _: () = assert!(HEADER_SIZE == 8, "GcHeader must be exactly 8 bytes");
const _: () = assert!(
    std::mem::align_of::<GcHeader>() <= 8,
    "GcHeader alignment must be <= 8 bytes"
);
// The baked flag-byte offset must match the real field: the inline barrier
// loads `flags` at this displacement off the header base.
const _: () = assert!(std::mem::offset_of!(GcHeader, flags) == HEADER_FLAGS_BYTE_OFFSET);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_is_8_bytes() {
        assert_eq!(HEADER_SIZE, 8);
    }

    #[test]
    fn image_preserves_extent_and_pin_but_retires_swept_payloads() {
        let header = GcHeader::new(17, 0x123456);
        header.set_allocation_site(37);
        header.set_mark_color(MarkColor::Black);
        header.set_remembered();
        header.flags.fetch_or(FLAG_PINNED, Ordering::Relaxed);
        let mut bytes = [0xff; HEADER_SIZE + 1];
        header.with_layout_lock(|| {
            assert!(header.write_image(&mut bytes));
        });
        assert_eq!(bytes[..4], [17, FLAG_PINNED, 0, 0]);
        assert_eq!(bytes[4..8], 0x123456u32.to_ne_bytes());
        assert!(header.is_marked() && header.is_remembered());
        header.set_swept();
        assert!(!header.write_image(&mut bytes));
        assert_eq!(bytes[..4], [FREE_TAG, 0, 0, 0]);
        assert_eq!(bytes[4..8], 0x123456u32.to_ne_bytes());
        assert_eq!(bytes[HEADER_SIZE], 0xff);
    }

    #[test]
    fn fresh_header_is_white_old_gen() {
        let h = GcHeader::new(7, 64);
        assert_eq!(h.type_tag(), 7);
        assert_eq!(h.size_bytes(), 64);
        assert_eq!(h.payload_size(), 56);
        assert_eq!(h.mark_color(), MarkColor::White);
        assert!(!h.is_young());
        assert!(!h.is_forwarded());
    }

    #[test]
    fn young_header_carries_young_flag() {
        let h = GcHeader::new_young(3, 32);
        assert!(h.is_young());
        assert!(!h.try_shade_old());
        assert_eq!(h.mark_color(), MarkColor::White);
        h.promote_to_old();
        assert!(h.try_shade_old());
        assert!(!h.try_shade_old());
        assert!(!h.is_young());
    }

    #[test]
    fn mark_color_round_trip() {
        let h = GcHeader::new_young(0, 16);
        h.set_mark_color(MarkColor::Gray);
        assert_eq!(h.mark_color(), MarkColor::Gray);
        h.set_mark_color(MarkColor::Black);
        assert_eq!(h.mark_color(), MarkColor::Black);
        assert!(h.is_young(), "young flag preserved across mark color");
        h.clear_mark();
        assert_eq!(h.mark_color(), MarkColor::White);
    }

    #[test]
    fn trimmed_header_keeps_site_and_mark_state_in_native_layout() {
        let header = GcHeader::new_young_at_site(21, 80, 0x317);
        header.set_mark_color(MarkColor::Black);
        let bytes = header.into_trimmed_word().to_ne_bytes();
        assert_eq!(bytes[0], 21);
        assert_eq!(
            bytes[HEADER_FLAGS_BYTE_OFFSET],
            FLAG_YOUNG | MarkColor::Black as u8
        );
        assert_eq!(bytes[2..4], 0x317_u16.to_ne_bytes());
        assert_eq!(bytes[4..], 72_u32.to_ne_bytes());
    }

    #[test]
    fn black_alloc_constructor() {
        let h = GcHeader::new_young_black(0, 16);
        assert!(h.is_young());
        assert_eq!(h.mark_color(), MarkColor::Black);
    }
}

#[test]
fn layout_lock_releases_on_unwind() {
    let header = GcHeader::new(1, 16);
    let result = std::panic::catch_unwind(|| {
        header.with_layout_lock(|| {
            assert_ne!(header.flags.load(Ordering::Relaxed) & FLAG_LAYOUT_LOCKED, 0);
            panic!("abort layout visit");
        });
    });
    assert!(result.is_err());
    assert_eq!(header.flags.load(Ordering::Relaxed) & FLAG_LAYOUT_LOCKED, 0);
}
