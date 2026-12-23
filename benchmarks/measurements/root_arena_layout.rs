//! Measure root lookup and traversal in a frozen occupancy pattern.
//!
//! # Contents
//! Compare the production dense arena with a direct indexed read model.
//!
//! # Invariants
//! Both layouts resolve the same shuffled live keys. Setup, release and
//! allocation stay outside timing. Every pass checks its checksum.
//!
//! # See also
//! The accompanying 2026-12-23-root-arena-layout.md measurement.

#![forbid(unsafe_code)]

#[path = "../../crates/otter-gc/src/root_arena.rs"]
mod root_arena;

use root_arena::RootArena;
use std::{hint::black_box, time::Instant};

const SLOTS: usize = 1 << 18;
const PASSES: usize = 32;

#[inline(never)]
fn visit(sum: &mut u64, value: u32) {
    *sum += u64::from(value);
}

fn measure(count: usize, expected: u64, mut pass: impl FnMut() -> u64) -> f64 {
    let start = Instant::now();
    for _ in 0..PASSES {
        assert_eq!(black_box(pass()), expected);
    }
    start.elapsed().as_nanos() as f64 / (PASSES * count) as f64
}

fn main() {
    println!("stride,round,dense_get,direct_get,dense_visit,bitmap_visit");
    for stride in [1, 8, 64, 1024] {
        let mut arena = RootArena::default();
        let mut live = vec![0u64; SLOTS / 64];
        let mut direct = vec![(0u32, 0u32); SLOTS];
        let mut keys: Vec<_> = (1..=SLOTS as u32).map(|v| arena.insert(v)).collect();
        keys.retain(|&key| {
            let i = key.index() as usize;
            if !i.is_multiple_of(stride) {
                assert_eq!(arena.remove(key), Some(i as u32 + 1));
                return false;
            }
            live[i / 64] |= 1 << (i % 64);
            direct[i] = (key.generation(), i as u32 + 1);
            true
        });
        let mut seed = 1234u32;
        for i in (1..keys.len()).rev() {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            keys.swap(i, seed as usize % (i + 1));
        }
        let owner = arena.id();
        let probes: Vec<_> = keys
            .iter()
            .map(|k| (owner, k.index(), k.generation()))
            .collect();
        let count = keys.len();
        let expected = arena.values().map(|&v| u64::from(v)).sum();
        for round in 0..=16 {
            let mut order = [0, 1, 2, 3];
            order.rotate_left(round % 4);
            let mut ns = [0.; 4];
            for case in order {
                ns[case] = measure(count, expected, || match case {
                    0 => {
                        let arena = black_box(&arena);
                        black_box(&keys)
                            .iter()
                            .map(|&key| u64::from(*arena.get(key).unwrap()))
                            .sum()
                    }
                    1 => {
                        let slots = black_box(&direct);
                        let owner = black_box(owner);
                        black_box(&probes)
                            .iter()
                            .map(|&(id, index, generation)| {
                                assert_eq!(owner, id);
                                let (current, value) = slots[index as usize];
                                assert_eq!(current, generation);
                                u64::from(value)
                            })
                            .sum()
                    }
                    2 => {
                        let mut sum = 0;
                        for &value in black_box(&arena).values() {
                            visit(&mut sum, value);
                        }
                        sum
                    }
                    _ => {
                        let slots = black_box(&direct);
                        let mut sum = 0;
                        for (i, &word) in black_box(&live).iter().enumerate() {
                            let mut bits = word;
                            while bits != 0 {
                                let slot = i * 64 + bits.trailing_zeros() as usize;
                                visit(&mut sum, slots[slot].1);
                                bits &= bits - 1;
                            }
                        }
                        sum
                    }
                });
            }
            if round != 0 {
                println!("{stride},{round},{},{},{},{}", ns[0], ns[1], ns[2], ns[3]);
            }
        }
    }
}
