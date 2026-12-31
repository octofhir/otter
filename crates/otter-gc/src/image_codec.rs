//! Little-endian byte writer and bounds-checked reader for startup images.
//!
//! # Contents
//! - [`ImageWriter`] appends scalars, strings and initialized page runs.
//! - Page fragments contain only initialized bytes from registered writers.
//! - [`ImageReader`] — reads them back; every read is bounds-checked and a
//!   short or malformed stream answers `None`.
//!
//! # Invariants
//! - Scalars are fixed-width little-endian; byte strings and strings are a
//!   `u32` length followed by their bytes.
//! - Counts are bounded by the remaining bytes and the minimum encoded
//!   record width before callers reserve storage. This checks framing only.
//!
//! # See also
//! - [`crate::heap_image`] — the page image these encode.

#![forbid(unsafe_code)]

/// Appends an image's fields to one byte buffer.
#[derive(Debug, Default)]
pub struct ImageWriter {
    bytes: Vec<u8>,
}

impl ImageWriter {
    /// An empty writer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Encoded size so a bounded producer can check its next field.
    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }

    /// The bytes written so far.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// Append one byte.
    pub fn u8(&mut self, value: u8) {
        self.bytes.push(value);
    }

    /// Append a `u32`.
    pub fn u32(&mut self, value: u32) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    /// Append a `u64`.
    pub fn u64(&mut self, value: u64) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    /// Append a length that fits `u32`.
    ///
    /// # Panics
    /// When `len` exceeds `u32::MAX`; no image field is that long.
    pub fn len(&mut self, len: usize) {
        self.u32(u32::try_from(len).expect("image field length fits u32"));
    }

    /// Append a length-prefixed byte string.
    pub fn bytes(&mut self, bytes: &[u8]) {
        self.len(bytes.len());
        self.fragment(bytes);
    }

    /// Already initialized page spans can be appended in a single copy.
    pub(crate) fn fragment(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }

    /// Expand omitted filler payloads without borrowing a donor range.
    pub(crate) fn zeroes(&mut self, len: usize) {
        self.bytes.resize(self.bytes.len() + len, 0);
    }

    /// Append a length-prefixed UTF-8 string.
    pub fn str(&mut self, text: &str) {
        self.bytes(text.as_bytes());
    }

    /// Append length-prefixed UTF-16 units.
    pub fn units(&mut self, units: &[u16]) {
        self.len(units.len());
        self.bytes.reserve(size_of_val(units));
        self.bytes
            .extend(units.iter().flat_map(|unit| unit.to_le_bytes()));
    }
}

/// Reads an image's fields back from a byte slice.
#[derive(Debug, Clone, Copy)]
pub struct ImageReader<'a> {
    bytes: &'a [u8],
}

impl<'a> ImageReader<'a> {
    /// A reader over `bytes`.
    #[must_use]
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    /// Whether every byte was read.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// The next `len` bytes.
    pub fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        if self.bytes.len() < len {
            return None;
        }
        let (head, rest) = self.bytes.split_at(len);
        self.bytes = rest;
        Some(head)
    }

    /// One byte.
    pub fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|bytes| bytes[0])
    }

    /// A `u32`.
    pub fn u32(&mut self) -> Option<u32> {
        self.take(4)
            .map(|bytes| u32::from_le_bytes(bytes.try_into().expect("four bytes")))
    }

    /// A `u64`.
    pub fn u64(&mut self) -> Option<u64> {
        self.take(8)
            .map(|bytes| u64::from_le_bytes(bytes.try_into().expect("eight bytes")))
    }

    /// Read a count only if even the shortest records fit the remaining bytes.
    /// Include length prefixes and discriminants in `minimum_width`.
    pub fn record_count(&mut self, minimum_width: usize) -> Option<usize> {
        let count = self.u32()? as usize;
        (count <= self.bytes.len().checked_div(minimum_width)?).then_some(count)
    }

    /// Decode the canonical one-byte representation of a boolean.
    pub fn boolean(&mut self) -> Option<bool> {
        match self.u8()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }

    /// A length-prefixed byte string.
    pub fn bytes(&mut self) -> Option<&'a [u8]> {
        let len = self.u32()? as usize;
        self.take(len)
    }

    /// A length-prefixed UTF-8 string.
    pub fn str(&mut self) -> Option<&'a str> {
        std::str::from_utf8(self.bytes()?).ok()
    }

    /// Length-prefixed UTF-16 units.
    pub fn units(&mut self) -> Option<Vec<u16>> {
        let len = self.u32()? as usize;
        let bytes = self.take(len.checked_mul(2)?)?;
        Some(
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes(*pair))
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragments_preserve_unaligned_prefixes_and_short_tails() {
        let bytes = std::array::from_fn::<_, 131, _>(|i| i as u8);
        for start in [0, 1, 7, 15] {
            for len in 0..=96 {
                let mut writer = ImageWriter::new();
                writer.u8(0xfc);
                writer.fragment(&bytes[start..start + len]);
                writer.u8(0xfd);
                let out = writer.into_bytes();
                assert_eq!(out[0], 0xfc);
                assert_eq!(out[1..=len], bytes[start..start + len]);
                assert_eq!(out[len + 1], 0xfd);
            }
        }
    }

    #[test]
    fn counts_require_complete_records_and_flags_are_canonical() {
        for width in [1, 4, 8, 9, 13, 16, 22] {
            let mut input = 2u32.to_le_bytes().to_vec();
            input.resize(4 + 2 * width, 0);
            assert_eq!(ImageReader::new(&input).record_count(width), Some(2));
            input.pop();
            assert_eq!(ImageReader::new(&input).record_count(width), None);
        }
        assert_eq!(ImageReader::new(&[0; 4]).record_count(0), None);
        assert_eq!(ImageReader::new(&[255; 8]).record_count(usize::MAX), None);
        assert_eq!(ImageReader::new(&[0; 4]).record_count(16), Some(0));
        let mut input = ImageReader::new(&[0, 1, 2, 255]);
        assert_eq!(input.boolean(), Some(false));
        assert_eq!(input.boolean(), Some(true));
        assert_eq!(input.boolean(), None);
        assert_eq!(input.boolean(), None);
        assert_eq!(input.boolean(), None);
    }

    #[test]
    fn fields_round_trip_and_a_short_stream_reads_none() {
        let mut writer = ImageWriter::new();
        writer.u8(7);
        writer.u32(0xdead_beef);
        writer.u64(u64::MAX - 1);
        writer.str("otter");
        writer.units(&[0x61, 0xd800]);
        let bytes = writer.into_bytes();
        let mut reader = ImageReader::new(&bytes);
        assert_eq!(reader.u8(), Some(7));
        assert_eq!(reader.u32(), Some(0xdead_beef));
        assert_eq!(reader.u64(), Some(u64::MAX - 1));
        assert_eq!(reader.str(), Some("otter"));
        assert_eq!(reader.units(), Some(vec![0x61, 0xd800]));
        assert!(reader.is_empty());
        let mut short = ImageReader::new(&bytes[..bytes.len() - 1]);
        short.u8();
        short.u32();
        short.u64();
        short.str();
        assert_eq!(short.units(), None);
    }
}
