//! Stress the portable checkpoint decoder without entering the VM.
//!
//! # Contents
//! A cyclic array graph alongside a Promise chain, exact limit checks on a
//! small stack, and deterministic mutations of the same wire records.
//!
//! # Invariants
//! Every accepted reference resolves. Only produced Promises may be present.
//! Decoding and dropping a graph must not recurse with its logical depth.
//!
//! # See also
//! [`super::jobs`] validates the subscription tree before installation.

use super::*;

fn reference(w: &mut ImageWriter, id: usize) {
    w.u8(REFERENCE);
    w.len(id);
}

fn checkpoint(promises: usize, arrays: usize) -> Vec<u8> {
    let mut w = ImageWriter::new();
    w.u64(0);
    w.len(1);
    w.str("start");
    w.u8(1);
    reference(&mut w, 0); // argument and root alias the first array
    reference(&mut w, 1);
    for child in 2..=promises {
        w.len(1);
        w.u8(0);
        w.u8(0);
        reference(&mut w, child);
    }
    w.len(0);
    w.len(1);
    w.u8(0);
    w.str("data");
    reference(&mut w, 0);
    for i in 0..arrays {
        w.u8(ARRAY);
        w.len(1);
        reference(&mut w, if i + 1 == arrays { 0 } else { promises + i + 1 });
        if i == 0 {
            for _ in 0..promises {
                w.u8(PROMISE);
            }
        }
    }
    w.into_bytes()
}

fn decode(bytes: &[u8]) -> Result<GlobalData<'_>, &'static str> {
    GlobalData::decode(
        bytes,
        &["data"],
        CheckpointBindings {
            reactions: &["start"],
            ..Default::default()
        },
    )
}

#[test]
fn deep_graph_and_subscriptions_fit_on_a_small_stack() {
    std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(|| {
            // Two reaction fields, one field per downstream subscription,
            // one global property and one element per array.
            let promises = jobs::MAX_JOBS;
            let arrays = MAX_VALUES - promises - 2;
            let bytes = checkpoint(promises, arrays);
            let graph = decode(&bytes).unwrap();
            assert_eq!(graph.nodes.len(), promises + arrays);
            assert!(matches!(
                graph.nodes.last().unwrap().fields[0].1,
                Field::Ref(0)
            ));
            drop(graph);
            assert!(decode(&bytes[..bytes.len() - 1]).is_err());
            assert!(decode(&checkpoint(promises, arrays + 1)).is_err());
            assert!(decode(&checkpoint(promises + 1, arrays - 1)).is_err());
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn mixed_checkpoint_mutations_keep_references_in_bounds() {
    // Fixed seed makes failures reproducible in the normal test suite.
    let mut seed = 0xa71c_05e3_u32;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as usize
    };
    let mut accepted = 0;
    for case in 0..4096 {
        let mut bytes = checkpoint(1 + next() % 16, 1 + next() % 32);
        for _ in 0..1 + next() % 4 {
            if bytes.is_empty() {
                break;
            }
            let start = next() % bytes.len();
            let end = (start + 1 + next() % 8).min(bytes.len());
            match next() % 5 {
                0 => bytes.truncate(start),
                1 => {
                    bytes.drain(start..end);
                }
                2 => {
                    let fragment = bytes[start..end].to_vec();
                    bytes.splice(start..start, fragment);
                }
                3 => bytes[start..end].fill(0xff),
                _ => bytes[start] ^= 1 << (next() % 8),
            }
        }
        if let Ok(graph) = decode(&bytes) {
            accepted += 1;
            assert!(graph.spent <= MAX_SPENT);
            for node in std::iter::once(&graph.roots).chain(&graph.nodes) {
                for (_, field) in &node.fields {
                    if let Field::Ref(id) = field {
                        assert!(*id < graph.nodes.len(), "mutation {case}");
                    }
                }
            }
        }
    }
    assert!(accepted > 0 && accepted < 4096);
}
