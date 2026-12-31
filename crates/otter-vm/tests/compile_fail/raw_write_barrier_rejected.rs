use otter_gc::raw::RawGc;

fn bypass(
    heap: &mut otter_gc::GcHeap,
    parent: otter_gc::Gc<otter_gc::test_support::OpaqueLeaf>,
    child: RawGc,
) {
    heap.write_barrier(parent, child);
    let _ = child.header_type_tag();
}

fn main() {}
