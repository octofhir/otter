// Numeric words and image coordinates must never manufacture a live edge.
use otter_gc::{GcEdge, ImageOffset, raw::RawGc};
use otter_vm::Value;

fn main() {
    let _ = RawGc(8);
    let mut raw = RawGc::NULL;
    raw.0 = 8;
    let _ = raw.checked_cast::<otter_gc::test_support::OpaqueLeaf>();
    let _ = Value::from_cell(raw);
    let _ = GcEdge::from_raw(raw);
    let _ = Value::from_abi_bits(8);
    let _ = Value::from_bits(8);
    let _ = GcEdge::from_gc(ImageOffset(8));
}
