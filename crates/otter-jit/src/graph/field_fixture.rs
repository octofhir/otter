//! Checked backing storage for native own-field tests on both targets.
//!
//! # Contents
//! - [Fields] owns a mock object and two selectable suffix banks.
//! - [Bank] chooses the slab used for setup and independent result checks.
//!
//! # Invariants
//! The buffer never resizes. Header and field operations use checked slice
//! indices and preserve the other half of the compressed handle word.
//! Only the generated probe interprets a compressed handle as an address.
//! No borrowed element is live when the probe receives the object base.
//!
//! # See also
//! [otter_vm::object::FieldLayout] supplies the actual compiler offsets.

#![forbid(unsafe_code)]

use otter_vm::object::{FieldLayout, FieldLocation};

#[derive(Clone, Copy)]
pub(super) enum Bank {
    First,
    #[cfg(target_arch = "x86_64")]
    Second,
}

impl Bank {
    fn start(self) -> usize {
        match self {
            Self::First => 100,
            #[cfg(target_arch = "x86_64")]
            Self::Second => 180,
        }
    }
}

pub(super) struct Fields {
    layout: FieldLayout,
    words: Box<[u64]>,
}

impl Fields {
    pub(super) fn new(layout: FieldLayout) -> Self {
        let mut result = Self {
            layout,
            words: vec![0x7766_5544_3322_1100; 6200].into_boxed_slice(),
        };
        result.select(Bank::First);
        result
    }

    pub(super) fn receiver(&mut self) -> u64 {
        self.words.as_mut_ptr() as u64
    }

    pub(super) fn select(&mut self, bank: Bank) {
        let object = self.receiver();
        let slab = std::ptr::from_mut(&mut self.words[bank.start()]) as u64;
        assert_eq!(object >> 32, slab >> 32, "fixture spans two cage bases");
        let byte = self.layout.slab_handle_byte as usize;
        assert!(byte.is_multiple_of(4));
        let slot = &mut self.words[byte / 8];
        let mut bytes = slot.to_ne_bytes();
        let offset = byte % 8;
        bytes[offset..offset + 4].copy_from_slice(&(slab as u32).to_ne_bytes());
        *slot = u64::from_ne_bytes(bytes);
    }

    fn index(&self, field: FieldLocation, bank: Bank) -> usize {
        let (base, offset) = if field.is_inline() {
            (0, self.layout.inline_byte(field))
        } else {
            (
                bank.start(),
                self.layout.slab_words_byte + field.byte_offset(),
            )
        };
        assert!(offset.is_multiple_of(8));
        base + offset as usize / 8
    }

    pub(super) fn seed_int32(&mut self, field: FieldLocation, value: i32) {
        let index = self.index(field, Bank::First);
        self.words[index] = otter_vm::Value::number_i32(value).to_bits();
    }

    pub(super) fn read(&self, field: FieldLocation, bank: Bank) -> u64 {
        self.words[self.index(field, bank)]
    }

    #[cfg(target_arch = "x86_64")]
    pub(super) fn header(&self) -> u64 {
        self.words[0]
    }
}
