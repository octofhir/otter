//! Private, fixed-address storage for property actions.
//!
//! # Contents
//! Demand-zero pages on macOS and a portable zeroed allocation.
//!
//! # Invariants
//! All-zero bits encode an empty row. Every row is cache-line aligned,
//! stays at its initial address and is mutated through its Cell. No row
//! owns a destructor. The allocation outlives every generated probe.
//!
//! # See also
//! [`super::PropertyActionCache`] owns proof references and the GC walk.

use super::{Cell, PropertyActionEntry, SETS, WAYS};

const COUNT: usize = SETS * WAYS;
const BYTES: usize = COUNT * size_of::<PropertyActionEntry>();
const ALIGN: usize = align_of::<PropertyActionEntry>();

#[derive(Debug)]
pub(super) enum Rows {
    Heap(Box<[Cell<std::mem::MaybeUninit<u8>>]>),
    #[cfg(all(target_os = "macos", not(miri)))]
    Mapped(Mapping),
}

impl Rows {
    pub(super) fn new() -> Self {
        // Darwin's allocator can memset a recycled 4 MiB block on every
        // restore. Fresh anonymous pages stay uncommitted until first use.
        #[cfg(all(target_os = "macos", not(miri)))]
        if let Some(mapping) = Mapping::new() {
            return Self::Mapped(mapping);
        }
        Self::heap()
    }

    fn heap() -> Self {
        // Ordinary byte alignment lets calloc supply demand-zero pages.
        // Reserve enough slack to align the first row inside the block.
        // SAFETY: Cell<MaybeUninit<u8>> accepts all bits, including padding
        // left uninitialized by later typed row writes.
        Self::Heap(unsafe { Box::new_zeroed_slice(BYTES + ALIGN - 1).assume_init() })
    }
}

impl std::ops::Deref for Rows {
    type Target = [Cell<PropertyActionEntry>];

    fn deref(&self) -> &Self::Target {
        let base = match self {
            Self::Heap(bytes) => {
                let ptr = bytes.as_ptr();
                ptr.wrapping_add(ptr.align_offset(ALIGN)).cast()
            }
            #[cfg(all(target_os = "macos", not(miri)))]
            Self::Mapped(mapping) => mapping.0.as_ptr().cast_const().cast(),
        };
        // SAFETY: the byte stride bounds the alignment offset by ALIGN - 1.
        // Both allocations hold BYTES aligned bytes for the borrow. Zero is
        // valid for every integer, handle, bool and action discriminant.
        // Subsequent writes use the typed Cells and their traced target words.
        unsafe { std::slice::from_raw_parts(base, COUNT) }
    }
}

#[cfg(all(target_os = "macos", not(miri)))]
#[derive(Debug)]
pub(super) struct Mapping(std::ptr::NonNull<libc::c_void>);

#[cfg(all(target_os = "macos", not(miri)))]
impl Mapping {
    fn new() -> Option<Self> {
        // SAFETY: a new private anonymous region, no file or fixed address.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                BYTES,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return None;
        }
        if ptr.is_null() || !ptr.addr().is_multiple_of(ALIGN) {
            // SAFETY: release the entire unused successful mapping.
            unsafe { libc::munmap(ptr, BYTES) };
            return None;
        }
        std::ptr::NonNull::new(ptr).map(Self)
    }
}

#[cfg(all(target_os = "macos", not(miri)))]
impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: the unique owner releases the original, unresized span.
        unsafe { libc::munmap(self.0.as_ptr(), BYTES) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn end_rows_are_aligned_and_isolated_on_both_backings() {
        let a = Rows::new();
        let b = Rows::heap();
        for rows in [&a, &b] {
            assert!(rows.as_ptr().addr().is_multiple_of(ALIGN));
            assert_eq!(rows.len(), COUNT);
        }
        for index in [0, COUNT - 1] {
            let mut row = a[index].get();
            assert_eq!(row.load_word, 0);
            row.load_word = 7;
            a[index].set(row);
            assert_eq!(a[index].get().load_word, 7);
            assert_eq!(b[index].get().load_word, 0);
        }
    }
}
