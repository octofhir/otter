//! Packed attributes for materialized string-keyed object slots.
//!
//! # Contents
//! - `Metas` reads records from a pinned byte slice.
//! - [SlotMetaBody] edits the initialized prefix of the same allocation.
//! - `slot_meta_table_from` builds a table with room for subsequent appends.
//!
//! # Invariants
//! Records contain only flags and two boolean bytes. The collector lends the
//! physical extent, while the header bounds the live prefix and append capacity.
//! The image writer copies only the initialized prefix of the byte bank.
//! Generated dictionary probes must agree with the encoded byte offsets.
//!
//! # See also
//! `super::dictionary` publishes offsets for generated property checks.

#![forbid(unsafe_code)]

use super::{PropertyFlags, SLOT_META_BODY_TYPE_TAG, SlotMeta};
use otter_gc::{BodyTracer, GcHeap, OutOfMemory, SitePlacement, heap::PendingRoots};

const WIDTH: usize = 3;
type Record = [u8; WIDTH];

const _: () = {
    assert!(size_of::<SlotMeta>() == WIDTH);
    assert!(std::mem::offset_of!(SlotMeta, flags) == 0);
    assert!(std::mem::offset_of!(SlotMeta, is_accessor) == 1);
    assert!(std::mem::offset_of!(SlotMeta, watched) == 2);
};

#[inline]
fn encode(meta: SlotMeta) -> Record {
    [
        meta.flags.bits(),
        u8::from(meta.is_accessor),
        u8::from(meta.watched),
    ]
}

#[inline]
fn decode(&[flags, accessor, watched]: &Record) -> SlotMeta {
    SlotMeta {
        flags: PropertyFlags::from_bits(flags),
        is_accessor: accessor != 0,
        watched: watched != 0,
    }
}

/// Handle to an object's materialized per-slot metadata table.
pub(crate) type SlotMetaHandle = otter_gc::Gc<SlotMetaBody>;

/// Header followed by three bytes per reserved dictionary slot.
#[repr(C)]
pub struct SlotMetaBody {
    capacity: u32,
    len: u32,
}

impl otter_gc::SafeTraceable for SlotMetaBody {
    otter_gc::image_scalars!(capacity, len; |body, tail| {
        let bytes = crate::heap_read::table_units(body, super::METAS);
        Metas::new(body, bytes).copy_to(tail);
    });
    const TYPE_TAG: u8 = SLOT_META_BODY_TYPE_TAG;

    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

#[derive(Clone, Copy, Default)]
pub(super) struct Metas<'a>(&'a [Record]);

impl<'a> Metas<'a> {
    #[inline]
    pub(super) fn new(body: &SlotMetaBody, bytes: &'a [u8]) -> Self {
        Self(&bytes.as_chunks::<WIDTH>().0[..body.len()])
    }

    pub(super) fn len(self) -> usize {
        self.0.len()
    }

    pub(super) fn is_empty(self) -> bool {
        self.0.is_empty()
    }

    #[inline]
    pub(super) fn get(self, index: usize) -> Option<SlotMeta> {
        self.0.get(index).map(decode)
    }

    pub(super) fn iter(self) -> impl ExactSizeIterator<Item = SlotMeta> + DoubleEndedIterator + 'a {
        self.0.iter().map(decode)
    }

    pub(super) fn copy_to(self, bytes: &mut [u8]) {
        bytes.as_chunks_mut::<WIDTH>().0[..self.len()].copy_from_slice(self.0);
    }
}

impl SlotMetaBody {
    pub(super) fn trailing_bytes(capacity: usize) -> usize {
        capacity.saturating_mul(WIDTH)
    }

    pub(super) fn new(capacity: usize, len: usize) -> Self {
        assert!(len <= capacity);
        Self {
            capacity: u32::try_from(capacity).expect("slot meta capacity exceeds u32"),
            len: len as u32,
        }
    }

    pub(super) fn capacity(&self) -> usize {
        self.capacity as usize
    }

    pub(super) fn len(&self) -> usize {
        self.len as usize
    }

    pub(super) fn get(&self, bytes: &[u8], index: usize) -> Option<SlotMeta> {
        Metas::new(self, bytes).get(index)
    }

    #[inline]
    fn live_mut<'a>(&self, bytes: &'a mut [u8]) -> &'a mut [Record] {
        &mut bytes.as_chunks_mut::<WIDTH>().0[..self.len()]
    }

    pub(super) fn set(&self, bytes: &mut [u8], index: usize, meta: SlotMeta) {
        self.live_mut(bytes)[index] = encode(meta);
    }

    pub(super) fn push(&mut self, bytes: &mut [u8], meta: SlotMeta) {
        assert!(
            self.len < self.capacity,
            "slot meta push without a reservation"
        );
        bytes.as_chunks_mut::<WIDTH>().0[self.len()] = encode(meta);
        self.len += 1;
    }

    pub(super) fn remove(&mut self, bytes: &mut [u8], index: usize) {
        let records = self.live_mut(bytes);
        assert!(index < records.len());
        records.copy_within(index + 1.., index);
        self.len -= 1;
    }

    pub(super) fn clear(&mut self) {
        self.len = 0;
    }

    pub(super) fn update_all(&self, bytes: &mut [u8], mut update: impl FnMut(&mut SlotMeta)) {
        for record in self.live_mut(bytes) {
            let mut meta = decode(record);
            update(&mut meta);
            *record = encode(meta);
        }
    }
}

/// Plain attribute records have no managed edges or insertion barriers.
pub(super) fn slot_meta_table_from(
    heap: &mut GcHeap,
    metas: &[SlotMeta],
    capacity: usize,
    external_visit: &mut PendingRoots<'_>,
) -> Result<SlotMetaHandle, OutOfMemory> {
    let capacity = capacity.max(metas.len()).max(1);
    heap.alloc_inline_units::<_, u8>(
        SlotMetaBody::new(capacity, metas.len()),
        SlotMetaBody::trailing_bytes(capacity),
        SitePlacement::Old,
        external_visit,
        |bytes, _| {
            for (record, &meta) in bytes.as_chunks_mut::<WIDTH>().0.iter_mut().zip(metas) {
                *record = encode(meta);
            }
        },
    )
}
