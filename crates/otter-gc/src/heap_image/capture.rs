//! Build an image under the heap's exclusive snapshot pause.
//!
//! # Contents
//! - [Layout] measures the capture and counts live objects during one header walk.
//! - [page] writes cells, gaps and sever offsets into one exact allocation.
//! - [PageBytes] holds initialized runs separated by omitted filler ranges.
//! - [ImagePayload] binds one paused payload to its source layout.
//!
//! # Invariants
//! Every header retains its logical offset. Omitted intervals contain only
//! dead bytes and never a header. Restore skips those intervals, while the
//! executable encoder emits zeros for them. No padding becomes a Rust value.
//! Directories follow the payload. A dense record restores in a single
//! copy. Sparse records leave each omitted filler payload untouched.
//!
//! # See also
//! - [super::PageRestore] installs the run before relocation.

#![forbid(unsafe_code)]

use super::{ImageError, PageImage};
use crate::header::{FREE_TAG, HEADER_SIZE};
use crate::heap::walk::PublishedPage;
use crate::page::{CELL_SIZE, PAGE_HEADER_SIZE, PAGE_SIZE, SpaceKind};
use crate::trace::{TraceBody, TraceTable};
use std::mem::MaybeUninit;

pub(crate) struct ImagePayload<'a>(&'a TraceTable, TraceBody<'a>);

impl<'a> ImagePayload<'a> {
    pub(crate) fn into_parts(self) -> (&'a TraceTable, TraceBody<'a>) {
        (self.0, self.1)
    }
}

const GAP_BYTES: usize = 2 * size_of::<u32>();
const OFFSET_BYTES: usize = size_of::<u32>();

// Omit a filler when its payload saves at least 48 bytes after the gap
// descriptor. Keep shorter runs contiguous for the dense restore path.
fn skip_payload(aligned: usize) -> bool {
    aligned >= HEADER_SIZE + GAP_BYTES + 48
}

#[derive(Default)]
struct Layout {
    payload: usize,
    gaps: usize,
    hooks: usize,
    objects: u64,
    live: u64,
}

impl Layout {
    fn measure(page: &PublishedPage<'_>, table: &TraceTable) -> Self {
        let mut plan = Self {
            payload: page.page().header().bump_cursor(),
            ..Self::default()
        };
        page.visit_headers(|header, aligned| {
            let tag = header.type_tag();
            if tag == FREE_TAG || !header.payload_is_current() {
                if skip_payload(aligned) {
                    plan.payload -= aligned - HEADER_SIZE;
                    plan.gaps += GAP_BYTES;
                }
            } else {
                plan.objects += 1;
                plan.live += u64::from(header.size_bytes());
                if table.has_sever_restored(tag) {
                    plan.hooks += OFFSET_BYTES;
                }
            }
        });
        plan
    }

    fn retained_len(&self) -> usize {
        self.payload + self.gaps + self.hooks
    }
}

pub(super) fn retained_len(page: &PublishedPage<'_>, table: &TraceTable) -> usize {
    Layout::measure(page, table).retained_len()
}

pub(super) fn page(
    published: PublishedPage<'_>,
    table: &TraceTable,
) -> Result<(PageImage, u64, u64), ImageError> {
    let page = published.page();
    let header = page.header();
    let len = header.bump_cursor();
    assert!(len <= page.span_pages() as usize * PAGE_SIZE);

    let plan = Layout::measure(&published, table);
    let mut storage = vec![0; plan.retained_len()].into_boxed_slice();
    let (data, metadata) = storage.split_at_mut(plan.payload);
    let (gaps, offsets) = metadata.split_at_mut(plan.gaps);
    let mut gaps = gaps.as_chunks_mut::<GAP_BYTES>().0.iter_mut();
    let mut offsets = offsets.as_chunks_mut::<OFFSET_BYTES>().0.iter_mut();
    // The directory supplies the span and published length. Only ownership
    // and the charge excluding holes survive a snapshot.
    data[..4].copy_from_slice(&(header.space() as u32).to_le_bytes());
    data[4..PAGE_HEADER_SIZE].copy_from_slice(&(header.allocated_bytes() as u32).to_le_bytes());
    let mut cursor = PAGE_HEADER_SIZE;
    let mut retained = PAGE_HEADER_SIZE;
    for cell in published.cells() {
        assert_eq!(cell.offset(), cursor);
        cursor += cell.aligned();
        let (head, rest) = data[retained..].split_at_mut(HEADER_SIZE);
        let live = cell.header().write_image(head);
        retained += HEADER_SIZE;
        let trailing = cell.aligned() - HEADER_SIZE;
        if !live && skip_payload(cell.aligned()) {
            let gap = gaps.next().expect("planned filler");
            gap[..4].copy_from_slice(&(retained as u32).to_le_bytes());
            gap[4..].copy_from_slice(&(trailing as u32).to_le_bytes());
            continue;
        }
        retained += trailing;
        if !live {
            continue;
        }
        let type_tag = cell.header().type_tag();
        let bytes = cell.header().payload_size() as usize;
        TraceBody::copy_image_payload(
            ImagePayload(table, TraceBody::from_cell(&cell)),
            &mut rest[..trailing][..bytes],
        )?;
        if table.has_sever_restored(type_tag) {
            offsets
                .next()
                .expect("planned sever hook")
                .copy_from_slice(&(cell.offset() as u32).to_le_bytes());
        }
    }
    assert_eq!(cursor, len);
    assert_eq!(retained, plan.payload);
    assert_eq!(gaps.len() + offsets.len(), 0);
    let image = PageImage {
        cage_offset: page.cage_offset(),
        span_pages: page.span_pages(),
        bytes: PageBytes::Captured {
            storage,
            len: u32::try_from(len).expect("page extent"),
            gaps: u32::try_from(plan.payload).expect("payload extent"),
            offsets: u32::try_from(plan.payload + plan.gaps).expect("hook position"),
        },
    };
    Ok((image, plan.objects, plan.live))
}

/// Captures own one compact allocation. Decoded pages borrow one contiguous
/// record, including the encoded length word between the payload and hooks.
pub(super) enum PageBytes<'a> {
    Captured {
        storage: Box<[u8]>,
        len: u32,
        gaps: u32,
        offsets: u32,
    },
    Encoded {
        storage: &'a [u8],
        len: u32,
    },
}

impl<'a> PageBytes<'a> {
    pub(super) fn decode(input: &mut crate::image_codec::ImageReader<'a>) -> Option<Self> {
        let len = input.u32()?;
        let mut start = *input;
        input.take(len as usize)?;
        let offsets = input.bytes()?;
        // Both reads were bounds checked against this same record.
        let storage = start.take(len as usize + OFFSET_BYTES + offsets.len())?;
        Some(Self::Encoded { storage, len })
    }

    pub(super) fn retained_len(&self) -> usize {
        match self {
            Self::Captured { storage, .. } => storage.len(),
            Self::Encoded { storage, .. } => storage.len() - OFFSET_BYTES,
        }
    }

    pub(super) fn len(&self) -> usize {
        match self {
            Self::Captured { len, .. } | Self::Encoded { len, .. } => *len as usize,
        }
    }

    pub(super) fn offsets(&self) -> &[u8] {
        match self {
            Self::Captured {
                storage, offsets, ..
            } => &storage[*offsets as usize..],
            Self::Encoded { storage, len } => &storage[*len as usize + OFFSET_BYTES..],
        }
    }

    /// The image word always starts the first initialized run. Gap
    /// descriptors, if present, are stored immediately after the payload.
    fn parts(&self) -> (&[u8], &[u8]) {
        match self {
            Self::Captured {
                storage,
                gaps,
                offsets,
                ..
            } => storage[..*offsets as usize].split_at(*gaps as usize),
            Self::Encoded { storage, len } => (&storage[..*len as usize], &[][..]),
        }
    }

    /// A range of initialized storage followed by its omitted byte count.
    fn runs(&self) -> impl Iterator<Item = (&[u8], usize)> {
        let (data, gaps) = self.parts();
        let mut start = 0;
        gaps.as_chunks::<GAP_BYTES>()
            .0
            .iter()
            .map(|gap| {
                let at = u32::from_le_bytes(gap[..4].try_into().unwrap());
                let skip = u32::from_le_bytes(gap[4..].try_into().unwrap());
                (at as usize, skip as usize)
            })
            .chain(std::iter::once((data.len(), 0)))
            .map(move |(end, skip)| {
                let chunk = &data[start..end];
                start = end;
                (chunk, skip)
            })
    }

    /// Read the image word from initialized storage, including sparse images.
    pub(super) fn metadata(&self) -> Option<(SpaceKind, usize)> {
        let (data, _) = self.parts();
        let owner = u32::from_le_bytes(data.get(..4)?.try_into().ok()?);
        let space = match owner {
            n if n == SpaceKind::Old as u32 => SpaceKind::Old,
            n if n == SpaceKind::Large as u32 => SpaceKind::Large,
            _ => return None,
        };
        let allocated =
            u32::from_le_bytes(data.get(4..PAGE_HEADER_SIZE)?.try_into().ok()?) as usize;
        (self.len().is_multiple_of(CELL_SIZE)
            && allocated.is_multiple_of(CELL_SIZE)
            && allocated <= self.len() - PAGE_HEADER_SIZE)
            .then_some((space, allocated))
    }

    pub(super) fn encode(&self, writer: &mut crate::image_codec::ImageWriter) {
        writer.len(self.len());
        for (chunk, skip) in self.runs() {
            writer.fragment(chunk);
            if skip != 0 {
                writer.zeroes(skip);
            }
        }
        writer.bytes(self.offsets());
    }

    pub(super) fn install(&self, mut destination: &mut [MaybeUninit<u8>]) {
        let (data, gaps) = self.parts();
        if gaps.is_empty() {
            destination.write_copy_of_slice(data);
            return;
        }
        for (chunk, skip) in self.runs() {
            let (run, rest) = destination.split_at_mut(chunk.len());
            run.write_copy_of_slice(chunk);
            destination = &mut rest[skip..];
        }
        assert!(destination.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image_codec::{ImageReader, ImageWriter};

    #[test]
    fn dense_words_and_hooks_have_disjoint_destinations() {
        use crate::trace::ImageScalar;
        let mut words = vec![u64::from_ne_bytes([37; 8]); PAGE_SIZE / 8 + 1];
        let len = size_of_val(words.as_slice());
        let mut storage = vec![11u8; len + OFFSET_BYTES];
        words.as_slice().write_image_scalar(&mut storage[..len]);
        assert_eq!(&storage[len..], &[11; OFFSET_BYTES]);
        storage[len..].copy_from_slice(&64_u32.to_le_bytes());
        let record = PageBytes::Captured {
            storage: storage.into_boxed_slice(),
            len: len as u32,
            gaps: len as u32,
            offsets: len as u32,
        };
        words[1] = 0;
        let (payload, gaps) = record.parts();
        assert!(gaps.is_empty());
        assert!(payload.iter().all(|&byte| byte == 37));
        assert_eq!(record.offsets(), &64_u32.to_le_bytes());
        let mut target = vec![MaybeUninit::uninit(); len + 2];
        let restored = target[1..=len].write_copy_of_slice(payload);
        assert_eq!(restored, payload);
        restored[0] = 0;
        assert_eq!(record.parts().0[0], 37);
    }

    #[test]
    fn packed_gaps_and_hooks_round_trip_in_an_unaligned_record() {
        let mut storage = vec![11u8; 24];
        storage[8..16].fill(22);
        storage[16..24].fill(33);
        for word in [8u32, 256, 16, 512, 264, 784] {
            storage.extend_from_slice(&word.to_le_bytes());
        }
        let captured = PageBytes::Captured {
            storage: storage.into_boxed_slice(),
            len: 792,
            gaps: 24,
            offsets: 40,
        };
        assert_eq!(captured.retained_len(), 48);
        let mut writer = ImageWriter::new();
        writer.u8(1);
        captured.encode(&mut writer);
        writer.u8(2);
        let bytes = writer.into_bytes();
        let mut input = ImageReader::new(&bytes[1..]);
        let decoded = PageBytes::decode(&mut input).unwrap();
        assert_eq!(input.u8(), Some(2));
        assert!(input.is_empty());
        assert_eq!(decoded.len(), captured.len());
        assert_eq!(decoded.retained_len(), 800);
        assert_eq!(decoded.offsets(), captured.offsets());
        let (expanded, skip) = decoded.runs().next().unwrap();
        assert_eq!(skip, 0);
        assert_eq!(&expanded[..8], &[11; 8]);
        assert_eq!(&expanded[8..264], &[0; 256]);
        assert_eq!(&expanded[264..272], &[22; 8]);
        assert_eq!(&expanded[272..784], &[0; 512]);
        assert_eq!(&expanded[784..], &[33; 8]);
        let mut writer = ImageWriter::new();
        decoded.encode(&mut writer);
        assert_eq!(writer.into_bytes(), &bytes[1..bytes.len() - 1]);
    }
}
