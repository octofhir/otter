//! Retire a tail-call stack reserve only after the last possible call.
//!
//! # Contents
//! - [remove_leaf_guards] inspects the straight-line suffix of each return.
//!
//! # Invariants
//! - Inlining alone never proves that a tail call stopped growing the
//!   stack. A splice can retain an ordinary call or a reentrant slow path.
//! - A branch ends the proof. No instruction between the guard and the
//!   physical return may call, suspend, throw or collect. An eager failure
//!   leaves this generation before its resumed operation executes.
//!
//! # See also
//! - [super::ir::TAIL_CALL_STACK_RESERVE] bounds ordinary tail transfers.
//! - [super::straighten] joins a spliced body to its return continuation.

#![forbid(unsafe_code)]

use super::ir::{BlockId, Graph, Kind};

pub(super) fn remove_leaf_guards(graph: &mut Graph, layout: &[BlockId]) {
    if graph.inlined.is_empty() {
        return;
    }
    for &block in layout {
        let data = graph.block(block);
        if !data
            .control
            .is_some_and(|id| matches!(graph.node(id).kind, Kind::Return))
        {
            continue;
        }
        for index in (0..data.body.len()).rev() {
            let id = graph.block(block).body[index];
            let node = graph.node(id);
            let effects = node.kind.properties();
            if effects.call
                || effects.runs_js
                || effects.may_collect
                || effects.can_throw
                || effects.lazy_deopt
                || node.lazy.is_some()
            {
                break;
            }
            if matches!(node.kind, Kind::CheckStackHeadroom) {
                graph.block_mut(block).body.remove(index);
                let guard = graph.node_mut(id);
                guard.block = None;
                guard.eager = None;
            }
        }
    }
}

#[test]
fn reentrant_load_separates_a_guarded_call_from_the_leaf_return() {
    use super::ir::{InlinedBody, Repr};

    let mut graph = Graph::default();
    graph.inlined.push(InlinedBody {
        function_id: 9,
        parent: 0,
        call_pc: 3,
        call_byte_pc: 12,
    });
    let block = graph.new_block();
    let input = graph.add_node(Kind::InitialRegister(0), &[], Repr::Tagged);
    let outer = graph.add_node(Kind::CheckStackHeadroom, &[], Repr::None);
    graph.origin = 1;
    let get = graph.add_node(
        Kind::LoadPropertyCached {
            pc: 0,
            length: true,
        },
        &[input],
        Repr::Tagged,
    );
    let inner = graph.add_node(Kind::CheckStackHeadroom, &[], Repr::None);
    for id in [input, outer, get, inner] {
        graph.node_mut(id).block = Some(block);
        graph.block_mut(block).body.push(id);
    }
    let ret = graph.add_node(Kind::Return, &[get], Repr::None);
    graph.node_mut(ret).block = Some(block);
    graph.block_mut(block).control = Some(ret);

    remove_leaf_guards(&mut graph, &[block]);
    assert_eq!(graph.block(block).body, [input, outer, get]);
    assert_eq!(graph.node(inner).block, None);
    assert_eq!(graph.node(outer).block, Some(block));
}
