//! Cost of resolving typed stable IDs and repairing offsets after evacuation.
//!
//! # Contents
//! - A frozen typed arena, a direct offset baseline and a shared permutation.
//!
//! # Invariants
//! - Both layouts read the same logical objects before and after each move.
//! - The arena brand is invariant. Generation mismatch rejects stale keys.
//! - Every object survives. This probe excludes allocation and recycling.
//!
//! # See also
//! - The sparse occupancy probe in root_arena_layout.rs.

#![forbid(unsafe_code)]

use std::hint::black_box;
use std::marker::PhantomData;
use std::time::Instant;

const SHIFT: u32 = 24;
const MASK: u32 = (1 << SHIFT) - 1;
const GENERATION: u32 = 1 << SHIFT;

type Brand<'a> = PhantomData<fn(&'a ()) -> &'a ()>;

#[derive(Clone, Copy)]
struct Id<'a>(u32, Brand<'a>);

struct Arena<'a> {
    // Low bits are the physical position. The high byte is the generation.
    positions: Vec<u32>,
    brand: Brand<'a>,
}

fn with_arena(n: u32, run: impl for<'a> FnOnce(Arena<'a>)) {
    assert!(n <= MASK);
    run(Arena {
        positions: (0..n).map(|i| i | GENERATION).collect(),
        brand: PhantomData,
    });
}

impl<'a> Arena<'a> {
    fn id(&self, i: u32) -> Id<'a> {
        Id(i | GENERATION, self.brand)
    }

    #[inline]
    fn position(&self, Id(key, _): Id<'a>) -> Option<usize> {
        let entry = *self.positions.get((key & MASK) as usize)?;
        ((entry ^ key) >> SHIFT == 0).then_some((entry & MASK) as usize)
    }

    #[inline(never)]
    fn relocate(&mut self, forwarding: &[u32]) {
        for entry in &mut self.positions {
            *entry = (*entry & !MASK) | forwarding[(*entry & MASK) as usize];
        }
    }
}

#[inline(never)]
fn relocate_direct(edges: &mut [u32], forwarding: &[u32]) {
    for edge in edges {
        *edge = forwarding[*edge as usize];
    }
}

#[inline(never)]
fn read_direct(edges: &[u32], bodies: &[u64]) -> u64 {
    edges.iter().map(|&i| bodies[i as usize]).sum()
}

#[inline(never)]
fn read_ids<'a>(arena: &Arena<'a>, edges: &[Id<'a>], bodies: &[u64]) -> u64 {
    edges
        .iter()
        .map(|&id| bodies[arena.position(id).unwrap()])
        .sum()
}

fn shuffle(values: &mut [u32], mut seed: u64) {
    for i in (1..values.len()).rev() {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        values.swap(i, (seed as usize) % (i + 1));
    }
}

fn trial(n: u32, fanout: usize) {
    with_arena(n, |mut arena| {
        assert_eq!(std::mem::size_of::<Id<'_>>(), 4);
        let mut stale = arena.id(0);
        stale.0 ^= 3 << SHIFT;
        assert!(arena.position(stale).is_none());
        let mut direct: Vec<_> = (0..n).cycle().take(n as usize * fanout).collect();
        shuffle(&mut direct, 123);
        let ids: Vec<_> = direct.iter().map(|&i| arena.id(i)).collect();
        let mut order: Vec<_> = (0..n).collect();
        shuffle(&mut order, 456);
        // Random disjoint swaps form their own inverse.
        let mut forwarding = vec![0; n as usize];
        for pair in order.chunks_exact(2) {
            forwarding[pair[0] as usize] = pair[1];
            forwarding[pair[1] as usize] = pair[0];
        }
        let before: Vec<_> = (1..=u64::from(n)).collect();
        let after: Vec<_> = forwarding.iter().map(|&i| before[i as usize]).collect();
        let expected = read_direct(&direct, &before);
        let repeats = (1_048_576 / direct.len()).max(2);
        assert_eq!(repeats % 2, 0);
        for round in 0..=16 {
            let mut ns = [0.; 4];
            for case in (0..4).map(|i| (round + i) % 4) {
                let start = Instant::now();
                for _ in 0..repeats {
                    match case {
                        0 => assert_eq!(read_direct(black_box(&direct), &before), expected),
                        1 => assert_eq!(read_ids(&arena, black_box(&ids), &before), expected),
                        2 => relocate_direct(black_box(&mut direct), &forwarding),
                        _ => arena.relocate(black_box(&forwarding)),
                    }
                }
                ns[case] = start.elapsed().as_nanos() as f64 / (repeats * direct.len()) as f64;
            }
            // Check actual identities, including a nontrivial evacuation,
            // outside the timer. A checksum alone cannot detect a permutation.
            for bodies in [&after, &before] {
                relocate_direct(&mut direct, &forwarding);
                arena.relocate(&forwarding);
                for (&edge, &id) in direct.iter().zip(&ids) {
                    assert_eq!(arena.position(id), Some(edge as usize));
                    assert_eq!(bodies[edge as usize], before[(id.0 & MASK) as usize]);
                }
            }
            if round > 0 {
                println!(
                    "{n},{fanout},{round},{:.4},{:.4},{:.4},{:.4}",
                    ns[0], ns[1], ns[2], ns[3]
                );
            }
        }
    });
}

fn main() {
    println!("objects,edges_per_object,round,direct_read,id_read,direct_repair,id_repair");
    for n in [4096, 262144] {
        for fanout in [1, 8] {
            trial(n, fanout);
        }
    }
}
