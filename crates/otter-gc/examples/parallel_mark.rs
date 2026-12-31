//! Measure full collections with a large, entirely rooted old generation.
//!
//! # Contents
//! - One CSV row per explicit pause after warmup.
//!
//! # Invariants
//! - Objects stay live in the same handle scope for every measured pause.
//! - Root construction and payload validation are outside the timer.
//!
//! # See also
//! - `site_pauses` measures young allocation and collection after root release.

#![forbid(unsafe_code)]

use otter_gc::{BodyTracer, GcHeap, HandleScope, SafeTraceable};
use std::time::Instant;

struct Leaf([u64; 12]);

impl SafeTraceable for Leaf {
    const TYPE_TAG: u8 = 0xf2;
    fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
}

fn main() {
    otter_gc::init_cage_with_size(512 * 1024 * 1024).expect("cage");
    let mut heap = GcHeap::new().expect("heap");
    heap.register_traceable::<Leaf>();
    let scope = HandleScope::new(heap.handle_stack());
    let mut roots = Vec::with_capacity(96_000);
    for id in 0..96_000 {
        roots.push(
            scope
                .alloc_old(&mut heap, Leaf([id; 12]))
                .expect("old cell"),
        );
    }
    let mut samples = Vec::with_capacity(30);
    for round in 0..35 {
        let start = Instant::now();
        heap.collect_full(&mut |_| {}).expect("full collection");
        let nanos = start.elapsed().as_nanos();
        if round >= 5 {
            samples.push(nanos);
        }
    }
    for (id, root) in roots.iter().enumerate() {
        root.read(&heap, |leaf| assert_eq!(leaf.0, [id as u64; 12]));
    }
    println!("full_ns");
    for nanos in samples {
        println!("{nanos}");
    }
}
