//! Project the length of a nonescaping RegExp replacement.
//!
//! # Contents
//! - Fuse a guarded replacement by an empty literal with its sole length read.
//!
//! # Invariants
//! The source call's guard and pre-effect state remain available on a miss.
//! Neither other instructions nor surviving frame states can read the
//! eliminated replacement string. The projection preserves the call's order
//! relative to legacy properties and lastIndex.
//!
//! # See also
//! - `super::regexp_captures` projects another nonescaping RegExp result.

use std::sync::Arc;

use otter_vm::{JitCompileSnapshot, native_abi::ExitReason};
use rustc_hash::FxHashMap;

use super::ir::{BlockId, Graph, Kind, NodeId, Repr};
use super::metadata::source_view;
use super::string_values::short_literal;
use crate::intrinsic_calls::IntrinsicMethodForm;

pub(super) fn reduce(
    graph: &mut Graph,
    layout: &[BlockId],
    view: &JitCompileSnapshot,
    inlined: &[Arc<JitCompileSnapshot>],
) {
    let mut lengths = FxHashMap::default();
    for &block in layout {
        for pair in graph.block(block).body.windows(2) {
            let (operation, length) = (pair[0], pair[1]);
            let call = graph.node(operation);
            let result = graph.node(length);
            if call.kind != Kind::BuiltinMethod(IntrinsicMethodForm::StringReplace)
                || call.eager.is_none()
                || result.kind != Kind::LoadStringLength
                || result.repr != Repr::Int32
                || result.inputs.as_slice() != [operation]
            {
                continue;
            }
            let [_, _, template] = call.inputs[..] else {
                continue;
            };
            if short_literal(
                &graph.node(template).kind,
                source_view(view, inlined, graph, template),
            )
            .is_none_or(|literal| !literal.as_bytes().is_empty())
                || source_view(view, inlined, graph, operation)
                    .optimized_exit_reasons
                    .get(&call.pc)
                    .is_some_and(|reasons| {
                        reasons.contains(&ExitReason::TypeMismatch)
                            || reasons.contains(&ExitReason::RuntimeTransition)
                    })
            {
                continue;
            }
            lengths.insert(operation, length);
        }
    }
    if lengths.is_empty() {
        return;
    }

    for &block in layout {
        let data = graph.block(block);
        for &user in data.phis.iter().chain(&data.body).chain(&data.control) {
            let op = graph.node(user);
            let mut observe = |value: NodeId| {
                if lengths.get(&value).is_some_and(|&length| length != user) {
                    lengths.remove(&value);
                }
            };
            for &input in &op.inputs {
                observe(input);
            }
            if let Some(state) = op.eager {
                for value in graph.state_values(state) {
                    observe(value);
                }
            }
            if let Some(state) = op.lazy {
                for value in graph.state_values(state) {
                    if value != user {
                        observe(value);
                    }
                }
            }
        }
    }
    if lengths.is_empty() {
        return;
    }

    let mut rewritten = FxHashMap::default();
    for (call, length) in lengths {
        let data = graph.node_mut(call);
        let [subject, regexp, _] = data.inputs[..] else {
            unreachable!()
        };
        data.kind = Kind::RegExpDeleteLength;
        data.inputs = [regexp, subject].into_iter().collect();
        data.repr = Repr::Int32;
        data.lazy = None;
        let eliminated = graph.node_mut(length);
        eliminated.block = None;
        eliminated.eager = None;
        eliminated.lazy = None;
        rewritten.insert(length, call);
    }
    let substitute = |value: &mut NodeId| {
        if let Some(&call) = rewritten.get(value) {
            *value = call;
        }
    };
    for data in &mut graph.nodes {
        data.inputs.iter_mut().for_each(substitute);
    }
    for state in &mut graph.frame_states {
        state.for_each_value_mut(substitute);
    }
    for &block in layout {
        graph
            .block_mut(block)
            .body
            .retain(|id| !rewritten.contains_key(id));
    }
}
