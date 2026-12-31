//! Placement, reuse and publication tests for executable regions.
//!
//! # Contents
//! - Best fit, page reclamation and reuse of executed code.
//!
//! # Invariants
//! - Replacing an allocation must preserve every live neighbour and
//!   execute only the new instructions at the reused address.
//!
//! # See also
//! - [super::CodeMemory] controls the placement granule for each target.

use super::CodeMemory;

#[test]
fn objects_are_packed_at_the_granule_and_hold_their_bytes() {
    let memory = CodeMemory::new();
    let granule = memory.granule();
    let a = memory.place(&[1, 2, 3]).unwrap();
    let bytes = vec![4; granule + 1];
    let b = memory.place(&bytes).unwrap();
    let c = memory.place(&[5]).unwrap();
    assert_eq!(a.bytes(), &[1, 2, 3]);
    assert_eq!(b.bytes(), bytes);
    assert_eq!(c.bytes(), &[5]);
    assert_eq!(a.ptr() as usize % granule, 0);
    // Each object starts where the previous reservation ends.
    assert_eq!(b.ptr() as usize, a.ptr() as usize + granule);
    assert_eq!(c.ptr() as usize, b.ptr() as usize + 2 * granule);
    assert_eq!(b.reserved(), 2 * granule);
    assert_eq!(memory.reserved_bytes(), super::REGION_BYTES);
}

#[test]
fn returned_space_merges_and_serves_the_smallest_fitting_request() {
    let memory = CodeMemory::new();
    let granule = memory.granule();
    let total = super::REGION_BYTES;
    let a = memory.place(&vec![0; granule]).unwrap();
    let b = memory.place(&vec![0; 3 * granule]).unwrap();
    let c = memory.place(&vec![0; granule]).unwrap();
    let b_start = b.ptr();
    drop(b);
    // The hole between `a` and `c` fits a request of its size or less.
    let d = memory.place(&vec![7; 2 * granule]).unwrap();
    assert_eq!(d.ptr(), b_start);
    drop((a, c, d));
    assert_eq!(memory.free_bytes(), total);
    // Everything merged back into one block: a request of the whole region fits.
    let whole = memory.place(&vec![0; total]).unwrap();
    assert_eq!(memory.reserved_bytes(), total);
    drop(whole);
}

#[test]
fn wholly_free_pages_are_released_and_taken_back() {
    let memory = CodeMemory::new();
    let page = memory.lock().page;
    // Put the block on a reclamation boundary even if the mapping only
    // has the smaller protection alignment.
    let start = memory.place(&[0]).unwrap();
    let next = start.ptr().addr() + start.reserved();
    let pad = next.next_multiple_of(page) - next;
    let _prefix = (pad > 0).then(|| memory.place(&vec![0; pad]).unwrap());
    let big = memory.place(&vec![9; 4 * page]).unwrap();
    let tail = memory.place(&[1]).unwrap();
    assert_eq!(memory.released_pages(), 0);
    drop(big);
    // Four pages lie wholly inside the free block. The fifth still
    // holds `tail`.
    assert_eq!(memory.released_pages(), 4);
    let again = memory.place(&vec![3; page + 1]).unwrap();
    assert_eq!(again.bytes(), &vec![3; page + 1][..]);
    assert_eq!(memory.released_pages(), 2);
    drop((tail, again));
}

#[test]
fn an_object_larger_than_a_region_gets_a_region_of_its_own() {
    let memory = CodeMemory::new();
    let large = memory.place(&vec![2; super::REGION_BYTES + 1]).unwrap();
    assert!(memory.reserved_bytes() > super::REGION_BYTES);
    assert_eq!(large.len(), super::REGION_BYTES + 1);
}

#[cfg(target_arch = "aarch64")]
#[test]
fn placed_code_runs() {
    // mov w0, #42 ; ret
    let code: [u8; 8] = [0x40, 0x05, 0x80, 0x52, 0xc0, 0x03, 0x5f, 0xd6];
    let memory = CodeMemory::new();
    let filler = memory.place(&[0; 3]).unwrap();
    let placed = memory.place(&code).unwrap();
    dynasmrt::cache_control::prepare_for_execution(placed.bytes());
    // SAFETY: the placed bytes are a complete leaf function returning w0.
    let function: extern "C" fn() -> u32 = unsafe { std::mem::transmute(placed.ptr()) };
    assert_eq!(function(), 42);
    drop(filler);
}

#[test]
fn empty_placement_has_an_exclusive_reservation() {
    let memory = CodeMemory::new();
    let empty = memory.place(&[]).unwrap();
    let neighbour = memory.place(&[7]).unwrap();
    assert!(empty.bytes().is_empty());
    assert_eq!(empty.reserved(), memory.granule());
    assert_ne!(empty.ptr(), neighbour.ptr());
    let first = empty.ptr();
    drop(empty);
    assert_eq!(memory.place(&[8]).unwrap().ptr(), first);
    assert_eq!(neighbour.bytes(), &[7]);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn reused_pages_run_new_code_while_a_neighbour_is_live() {
    let memory = CodeMemory::new();
    let page = super::os::page_bytes();
    #[cfg(target_vendor = "apple")]
    assert_eq!(memory.granule(), page);
    let place = |value: u8| {
        // mov eax, imm32; ret. Extend the reservation into the next page.
        let mut bytes = vec![0x90; page + 1];
        bytes[..6].copy_from_slice(&[0xb8, value, 0, 0, 0, 0xc3]);
        memory.place(&bytes).unwrap()
    };
    let run = |allocation: &super::CodeAllocation| {
        // SAFETY: both placements are complete leaf functions returning
        // eax. The borrow spans the entire call and no entry escapes.
        let function: extern "C" fn() -> u32 = unsafe { std::mem::transmute(allocation.ptr()) };
        function()
    };
    let original = place(42);
    let neighbour = place(99);
    let entry = original.ptr();
    assert_eq!(run(&original), 42);
    assert_eq!(run(&neighbour), 99);
    drop(original);
    for value in 0..32 {
        let replacement = place(value);
        assert_eq!(replacement.ptr(), entry);
        assert_eq!(run(&replacement), u32::from(value));
        assert_eq!(run(&neighbour), 99);
    }
}
