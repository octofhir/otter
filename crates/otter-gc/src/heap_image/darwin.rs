//! Opportunistic copy-on-write for large in-process image regions on macOS.
//!
//! # Contents
//! Share the aligned prefix on capture and restore. Copy the tail normally.
//!
//! # Invariants
//! Both ranges belong to this process. The destination is unpublished
//! Vec capacity or a writable cage region. Mach copies bytes with private write semantics.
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

/// Preserve the donor's bytes without eagerly copying a spanning payload.
/// A Vec retains ordinary allocator ownership even if the kernel shares
/// physical pages. Small pages would be dirtied by relocation anyway.
pub(super) fn capture(source: &[u8], span_pages: u32) -> Vec<u8> {
    if span_pages <= 1 {
        return source.to_vec();
    }
    let mut bytes = Vec::with_capacity(source.len());
    // SAFETY: fresh capacity covers the disjoint source. Only a successful
    // kernel copy initializes a prefix. The tail is appended below.
    let copied = unsafe {
        let copied = copy_prefix(source, bytes.as_mut_ptr());
        bytes.set_len(copied);
        copied
    };
    bytes.extend_from_slice(&source[copied..]);
    bytes
}

/// # Safety
/// The caller owns the unpublished destination spanning the image.
pub(super) unsafe fn restore(entry: &PageImage, dest: *mut u8) -> usize {
    if entry.span_pages <= 1 || !matches!(entry.bytes, Cow::Owned(_)) {
        return 0;
    }
    // SAFETY: the caller guarantees exclusive capacity for the entire image.
    unsafe { copy_prefix(&entry.bytes, dest) }
}

/// # Safety
/// The caller owns an unpublished, writable region at `dest` at least as
/// large as the captured bytes, disjoint from the source.
unsafe fn copy_prefix(bytes: &[u8], dest: *mut u8) -> usize {
    // 16 KiB is a common multiple of the 4 KiB and 16 KiB macOS VM pages.
    // An allocator may return a less aligned buffer. Never round outwards.
    const ALIGN: usize = 16 * 1024;
    let source = bytes.as_ptr();
    let len = bytes.len() & !(ALIGN - 1);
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

    #[test]
    fn capture_preserves_tail_and_isolates_writes() {
        let mut source = vec![0x56; (1 << 20) + 17];
        for offset in [0, 1] {
            let mut image = capture(&source[offset..], 5);
            assert_eq!(image, source[offset..]);
            source[offset] = 0x17;
            assert_eq!(image[0], 0x56);
            *image.last_mut().unwrap() = 0;
            assert_eq!(source.last(), Some(&0x56));
        }
    }

    // Whether a kernel chooses to share pages is not a correctness invariant.
    #[test]
    #[ignore = "requires an aligned allocator and macOS reporting Mach COW pages"]
    fn measure_private_pages_after_restore_and_write() {
        let _guard = CAGE_TEST_LOCK.lock().unwrap();
        const BYTES: usize = 8 << 20;
        let len = BYTES / size_of::<crate::compressed::RawGc>();
        let mut source = GcHeap::new().unwrap();
        let vector = OpaqueVector::allocate_old(&mut source, len).unwrap();
        let mut samples = [0_u128; 31];
        for sample in &mut samples {
            let start = std::time::Instant::now();
            let captured = source.capture_old_space().unwrap();
            *sample = start.elapsed().as_nanos();
            drop(std::hint::black_box(captured));
        }
        samples.sort_unstable();
        eprintln!("8 MiB capture median {} ns", samples[15]);
        let image = source.capture_old_space().unwrap();
        // Writing the donor cannot change the template's bytes.
        source.with_payload(vector, |body| body.set(len / 2, vector.raw()));
        drop(source);
        let mut target = GcHeap::new().unwrap();
        target.register_traceable::<OpaqueVector>();
        // SAFETY: captured above with the identical registered vector layout.
        let map = unsafe { target.restore_old_space(&image) }.unwrap();
        let restored = map
            .handle::<OpaqueVector>(&target, vector.raw().into())
            .unwrap();
        assert!(
            target
                .read_payload(restored, |body| body.get(len / 2))
                .is_null()
        );
        let region = target.image_pages().next().unwrap();
        let start = region.base_ptr().addr();
        // SAFETY: sysconf has no preconditions.
        let page_size = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap();
        let before = copied_pages(start, BYTES, page_size);
        let mut root = restored;
        target
            .collect_full(&mut |visit| visit.handle(&mut root))
            .unwrap();
        assert_eq!(root.raw(), restored.raw());
        let after_gc = copied_pages(start, BYTES, page_size);
        target.with_payload(restored, |body| {
            body.set(len / 2, restored.raw());
            true
        });
        let after = copied_pages(start, BYTES, page_size);
        eprintln!(
            "{} pages, private after restore {before}, after full GC {after_gc}, after write {after}",
            BYTES / page_size
        );
        assert_eq!(before, 1);
        assert_eq!(after_gc, before);
        assert_eq!(after, 2);
        drop(image);
        assert_eq!(
            target.read_payload(restored, |body| body.get(len / 2)),
            restored.raw()
        );
    }
}
