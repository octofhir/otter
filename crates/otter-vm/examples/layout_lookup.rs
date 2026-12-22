//! Measure warm host layout lookups for several schema counts under one tag.
//!
//! # Contents
//! Seven timed passes through a fixed permutation of three-field schemas.
//!
//! # Invariants
//! Populate the cache before timing. Check each returned layout against
//! its original identity. No JS object construction enters the timing loop.
//!
//! # See also
//! Run with `cargo run --release -p otter-vm --example layout_lookup`.

use otter_vm::{Interpreter, NativeCallInfo, NativeCtx};
use std::{hint::black_box, time::Instant};
fn main() {
    let mut vm = Interpreter::new().unwrap();
    NativeCtx::with_host_context(&mut vm, NativeCallInfo::default_call(), None, |ctx| {
        ctx.scope(|mut scope| {
            for count in [1, 16, 256, 2048] {
                let tag = scope.atom(&format!("record{count}"));
                let a = scope.atom("name");
                let b = scope.atom("value");
                let keys: Vec<_> = (0..count)
                    .map(|i| scope.atom(&format!("field{i}")))
                    .collect();
                let layouts: Vec<_> = keys
                    .iter()
                    .map(|key| scope.object_layout_for_atoms(&tag, &[&a, &b, key]).unwrap())
                    .collect();
                let mut times = [0; 7];
                for t in &mut times {
                    let start = Instant::now();
                    for i in 0..32768 {
                        let j = (i * 157) % count;
                        let hit = scope
                            .object_layout_for_atoms(&tag, &[&a, &b, black_box(&keys[j])])
                            .unwrap();
                        assert_eq!(hit, layouts[j]);
                    }
                    *t = start.elapsed().as_nanos() / 32768;
                }
                times.sort();
                println!("{count} signatures {} ns/hit", times[3]);
            }
        });
    });
}
