//! Opportunistic copy-on-write for large in-process image regions on macOS.
//!
//! # Contents
//! Copy the aligned prefix with Mach and leave any tail to the caller.
//!
//! # Invariants
//! Both ranges belong to this process. The destination is an unpublished,
//! writable cage region. Mach copies bytes with private write semantics.
//! No shared writable alias or source lifetime escapes the call.
//!
//! # See also
//! [`super::GcHeap::restore_old_space`] relocates references after copying.

use super::{Cow, PageImage};

unsafe extern "C" {
    static mach_task_self_: libc::mach_port_t;
    fn mach_vm_copy(
        task: libc::mach_port_t,
        source: u64,
        size: u64,
        destination: u64,
    ) -> libc::c_int;
}

/// # Safety
/// The caller owns an unpublished, writable region at `dest` at least as
/// large as the captured bytes, disjoint from the source.
pub(super) unsafe fn copy_prefix(entry: &PageImage, dest: *mut u8) -> usize {
    // Ordinary pages mix headers and pointer-rich objects. Relocation would
    // dirty most of them. Only dedicated spanning bodies use the kernel path.
    if entry.span_pages <= 1 || !matches!(entry.bytes, Cow::Owned(_)) {
        return 0;
    }
    // 16 KiB is a common multiple of the 4 KiB and 16 KiB macOS VM pages.
    // An allocator may return a less aligned buffer. Never round outwards.
    const ALIGN: usize = 16 * 1024;
    let source = entry.bytes.as_ptr();
    let len = entry.bytes.len() & !(ALIGN - 1);
    if len == 0 || !(source.addr() | dest.addr()).is_multiple_of(ALIGN) {
        return 0;
    }
    // SAFETY: Mach receives a readable source prefix and an exclusive
    // destination prefix per the caller's contract. Both ranges end at a
    // VM page boundary. On failure the caller overwrites the entire region.
    let status = unsafe { mach_vm_copy(mach_task_self_, source as u64, len as u64, dest as u64) };
    if status == 0 { len } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compressed::CAGE_TEST_LOCK;
    use crate::heap::GcHeap;
    use crate::test_support::OpaqueVector;

    unsafe extern "C" {
        fn mach_vm_page_query(
            task: libc::mach_port_t,
            offset: u64,
            disposition: *mut i32,
            refs: *mut i32,
        ) -> libc::c_int;
    }

    fn copied_pages(start: usize, bytes: usize, page_size: usize) -> usize {
        const VM_PAGE_QUERY_PAGE_COPIED: i32 = 0x20;
        (start..start + bytes)
            .step_by(page_size)
            .filter(|&address| {
                let (mut flags, mut refs) = (0, 0);
                // SAFETY: query only our own task. Both out parameters are
                // initialized local integers and the kernel retains neither.
                let rc = unsafe {
                    mach_vm_page_query(mach_task_self_, address as u64, &mut flags, &mut refs)
                };
                assert_eq!(rc, 0);
                flags & VM_PAGE_QUERY_PAGE_COPIED != 0
            })
            .count()
    }

    // Whether a kernel chooses to share pages is not a correctness invariant.
    #[test]
    #[ignore = "requires an aligned allocator and macOS reporting Mach COW pages"]
    fn measure_private_pages_after_restore_and_write() {
        let _guard = CAGE_TEST_LOCK.lock().unwrap();
        const BYTES: usize = 8 << 20;
        let len = BYTES / size_of::<crate::compressed::RawGc>();
        let mut source = GcHeap::new().unwrap();
        let vector = source
            .alloc_variable_with_roots(OpaqueVector::new(len), BYTES, &mut |_| {})
            .unwrap();
        let image = source.capture_old_space().unwrap();
        drop(source);
        let mut target = GcHeap::new().unwrap();
        target.register_traceable::<OpaqueVector>();
        // SAFETY: captured above with the identical registered vector layout.
        let map = unsafe { target.restore_old_space(&image) }.unwrap();
        let restored = map.relocate_gc(vector).unwrap();
        let region = target.image_pages().next().unwrap();
        let start = region.base_ptr().addr();
        // SAFETY: sysconf has no preconditions.
        let page_size = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap();
        let before = copied_pages(start, BYTES, page_size);
        target.with_payload(restored, |body| {
            body.set(len / 2, restored.raw());
            true
        });
        let after = copied_pages(start, BYTES, page_size);
        eprintln!(
            "{} pages, private after restore {before}, after write {after}",
            BYTES / page_size
        );
        assert_eq!(before, 1);
        assert_eq!(after, 2);
        drop(image);
        assert_eq!(
            target.read_payload(restored, |body| body.get(len / 2)),
            restored.raw()
        );
    }
}
