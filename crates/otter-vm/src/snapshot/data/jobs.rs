//! Named microtasks, Promise handlers and waiting async frames.
//!
//! # Contents
//! Read the donor FIFO, validate names and bind fresh target callbacks.
//!
//! # Invariants
//! Only the target supplies executable code. Both hosts explicitly
//! select own data properties. The receiver supplies the closure and realm.
//! Walk subscriptions breadth first from queued producers. Every result has
//! one producer. No disconnected cycles can be decoded. Custom capabilities,
//! complex frames and async context stay local.
//!
//! # See also
//! [`crate::microtask`] owns queue order and execution.

use super::frames;
use super::functions::{binding, bindings_for, resolve};
use super::{
    CheckpointBindings, Encoder, Field, INVALID, Interpreter, LIMIT, Local, NativeError,
    NativeScope, Node, PROMISE, Reader, Value, check_names,
};
use crate::microtask::MicrotaskKind;
use crate::promise::{PromiseCapability, PromiseReaction, PromiseReactionHandler, ReactionKind};
use std::collections::{HashSet, VecDeque};

pub(super) const MAX_JOBS: usize = 4096;
const UNSUPPORTED: &str = "expected a named default-realm call or ready native Promise reaction";

pub(super) fn capture(
    vm: &Interpreter,
    roles: CheckpointBindings<'_>,
    encoder: &mut Encoder,
) -> Result<(), &'static str> {
    let queue = vm.microtasks().checkpoint_jobs().ok_or(UNSUPPORTED)?;
    if queue.len() > MAX_JOBS {
        return Err(LIMIT);
    }
    let calls = bindings_for(vm, roles.callbacks)?;
    // The simple capture API authorizes one list for both roles.
    let distinct;
    let reactions = if roles.callbacks == roles.reactions {
        &calls
    } else {
        distinct = bindings_for(vm, roles.reactions)?;
        &distinct
    };
    let frames = bindings_for(vm, roles.resumes)?;
    let mut parents = VecDeque::new();
    encoder.output.len(queue.len());
    for task in queue.iter() {
        if task.realm_id != 0
            || !task.this_value.is_undefined()
            || !task.async_context.is_undefined()
        {
            return Err(UNSUPPORTED);
        }
        if let MicrotaskKind::AsyncResume {
            frame,
            cold,
            await_dst,
            fulfilled,
        } = &task.kind
        {
            let ([argument], None, Some(cold)) = (
                task.args.as_slice(),
                &task.result_capability,
                cold.as_deref(),
            ) else {
                return Err(UNSUPPORTED);
            };
            encoder.string(binding(vm, &frames, frame.self_value)?)?;
            encoder.output.u8(2);
            encoder.values += 2;
            let promise = frames::capture(vm, encoder, frame, cold, *await_dst, Some(*fulfilled))?;
            if !encoder.results.insert(promise.raw()) {
                return Err(UNSUPPORTED);
            }
            parents.push_back(promise);
            encoder.value(vm, *argument)?;
            encoder.value(vm, Value::promise(promise))?;
            continue;
        }
        if !matches!(task.kind, MicrotaskKind::Call) {
            return Err(UNSUPPORTED);
        }
        match (task.args.as_slice(), &task.result_capability) {
            ([], None) => {
                encoder.string(binding(vm, &calls, task.callee)?)?;
                encoder.output.u8(0);
            }
            ([argument], Some(cap)) if cap.is_bare() && cap.reject.is_undefined() => {
                encoder.string(binding(vm, reactions, task.callee)?)?;
                let promise = cap.promise.as_promise().ok_or(UNSUPPORTED)?;
                if !encoder.results.insert(promise.raw()) {
                    return Err(UNSUPPORTED);
                }
                parents.push_back(promise);
                encoder.output.u8(1);
                encoder.values += 2;
                if encoder.values > super::MAX_VALUES {
                    return Err(LIMIT);
                }
                encoder.value(vm, *argument)?;
                encoder.value(vm, cap.promise)?;
            }
            _ => return Err(UNSUPPORTED),
        }
    }
    let mut remaining = MAX_JOBS - queue.len();
    while let Some(parent) = parents.pop_front() {
        parent
            .as_pure()
            .ok_or(UNSUPPORTED)?
            .with_checkpoint_reactions(vm.gc_heap(), |fulfilled, rejected| {
                remaining = remaining.checked_sub(fulfilled.len()).ok_or(LIMIT)?;
                encoder.count(fulfilled.len())?;
                for (yes, no) in fulfilled.iter().zip(rejected) {
                    validate_reaction(yes, ReactionKind::Fulfill)?;
                    validate_reaction(no, ReactionKind::Reject)?;
                    if let PromiseReactionHandler::AsyncResume {
                        parked,
                        await_dst,
                        fulfilled: true,
                    } = yes.handler
                    {
                        if !matches!(no.handler, PromiseReactionHandler::AsyncResume {
                            parked: twin, await_dst: dst, fulfilled: false
                        } if twin == parked && dst == await_dst)
                            || !yes.capability.promise.is_undefined()
                            || !no.capability.promise.is_undefined()
                        {
                            return Err(UNSUPPORTED);
                        }
                        // Tag 2 replaces the first ordinary handler flag.
                        encoder.output.u8(2);
                        let child = crate::generator::inspect_parked_frame(
                            parked,
                            vm.gc_heap(),
                            |frame, cold| {
                                encoder.string(binding(vm, &frames, frame.self_value)?)?;
                                frames::capture(vm, encoder, frame, cold, await_dst, None)
                            },
                        )
                        .ok_or(UNSUPPORTED)??;
                        if !encoder.results.insert(child.raw()) {
                            return Err(UNSUPPORTED);
                        }
                        encoder.value(vm, Value::promise(child))?;
                        parents.push_back(child);
                        continue;
                    }
                    let child = yes.capability.promise.as_promise().ok_or(UNSUPPORTED)?;
                    if no
                        .capability
                        .promise
                        .as_promise()
                        .is_none_or(|p| p.raw() != child.raw())
                        || !encoder.results.insert(child.raw())
                    {
                        return Err(UNSUPPORTED);
                    }
                    for record in [yes, no] {
                        let PromiseReactionHandler::Call(handler) = record.handler else {
                            return Err(UNSUPPORTED);
                        };
                        if let Some(value) = handler {
                            encoder.output.u8(1);
                            encoder.string(binding(vm, reactions, value)?)?;
                        } else {
                            encoder.output.u8(0);
                        }
                    }
                    encoder.value(vm, yes.capability.promise)?;
                    parents.push_back(child);
                }
                Ok(())
            })
            .ok_or(UNSUPPORTED)??;
    }
    Ok(())
}

fn validate_reaction(record: &PromiseReaction, kind: ReactionKind) -> Result<(), &'static str> {
    if record.kind != kind
        || record.realm_id != 0
        || !record.async_context.is_undefined()
        || !record.capability.resolve.is_undefined()
        || !record.capability.reject.is_undefined()
    {
        return Err(UNSUPPORTED);
    }
    Ok(())
}

pub(super) struct Queue<'a> {
    ready: Vec<Job<'a>>,
    links: Vec<Subscription<'a>>,
}

struct Subscription<'a> {
    parent: usize,
    kind: SubscriptionKind<'a>,
    result: usize,
}

enum SubscriptionKind<'a> {
    Handlers(Option<&'a str>, Option<&'a str>),
    Await(&'a str, frames::Resume<'a>),
}

struct Job<'a> {
    name: &'a str,
    resume: Option<frames::Resume<'a>>,
    reaction: Option<(Field<'a>, usize)>,
}

pub(super) fn decode<'a>(
    reader: &mut Reader<'a>,
    CheckpointBindings {
        callbacks: calls,
        reactions,
        resumes,
        ..
    }: CheckpointBindings<'_>,
    environments: &mut Vec<frames::bindings::Environment<'a>>,
) -> Result<Queue<'a>, &'static str> {
    for names in [calls, reactions, resumes] {
        if !names.is_empty() {
            check_names(names)?;
        }
    }
    let calls: HashSet<_> = calls.iter().copied().collect();
    let resumes: HashSet<_> = resumes.iter().copied().collect();
    let reactions: HashSet<_> = reactions.iter().copied().collect();
    let count = reader.input.record_count(5).ok_or(INVALID)?;
    if count > MAX_JOBS {
        return Err(LIMIT);
    }
    let mut jobs = Vec::with_capacity(count);
    for _ in 0..count {
        let name = reader.input.str().ok_or(INVALID)?;
        let tag = reader.input.u8().ok_or(INVALID)?;
        let mut resume = None;
        let reaction = match tag {
            0 if calls.contains(name) => None,
            1 | 2
                if (tag == 1 && reactions.contains(name))
                    || (tag == 2 && resumes.contains(name)) =>
            {
                if tag == 2 {
                    resume = Some(frames::decode(reader, true, environments)?);
                }
                reader.remaining = reader.remaining.checked_sub(2).ok_or(LIMIT)?;
                let argument = reader.field(false).ok_or(INVALID)?;
                let Some(Field::Ref(result)) = reader.field(false) else {
                    return Err(INVALID);
                };
                Some((argument, result))
            }
            0..=2 => return Err("callback kind not allowed by receiving host"),
            _ => return Err(INVALID),
        };
        jobs.push(Job {
            name,
            reaction,
            resume,
        });
    }
    let mut parents: VecDeque<_> = jobs
        .iter()
        .filter_map(|job| job.reaction.as_ref().map(|(_, id)| *id))
        .collect();
    let mut targets: HashSet<_> = parents.iter().copied().collect();
    if targets.len() != parents.len() {
        return Err(INVALID);
    }
    let mut links = Vec::new();
    let mut remaining = MAX_JOBS - jobs.len();
    while let Some(parent) = parents.pop_front() {
        let count = reader.input.record_count(7).ok_or(INVALID)?;
        remaining = remaining.checked_sub(count).ok_or(LIMIT)?;
        reader.remaining = reader.remaining.checked_sub(count).ok_or(LIMIT)?;
        for _ in 0..count {
            let tag = reader.input.u8().ok_or(INVALID)?;
            let kind = if tag == 2 {
                let name = reader.input.str().ok_or(INVALID)?;
                if !resumes.contains(name) {
                    return Err("unlisted pending async frame");
                }
                SubscriptionKind::Await(name, frames::decode(reader, false, environments)?)
            } else {
                let read_handler =
                    |input: &mut otter_gc::image_codec::ImageReader<'a>, tag| match tag {
                        0 => Ok(None),
                        1 => {
                            let name = input.str().ok_or(INVALID)?;
                            if !reactions.contains(name) {
                                return Err("unlisted downstream handler");
                            }
                            Ok(Some(name))
                        }
                        _ => Err(INVALID),
                    };
                let fulfilled = read_handler(&mut reader.input, tag)?;
                let second = reader.input.u8().ok_or(INVALID)?;
                let rejected = read_handler(&mut reader.input, second)?;
                SubscriptionKind::Handlers(fulfilled, rejected)
            };
            let Some(Field::Ref(result)) = reader.field(false) else {
                return Err(INVALID);
            };
            if !targets.insert(result) {
                return Err(INVALID);
            }
            parents.push_back(result);
            links.push(Subscription {
                parent,
                kind,
                result,
            });
        }
    }
    Ok(Queue { ready: jobs, links })
}

pub(super) fn validate_results(jobs: &Queue<'_>, nodes: &[Node<'_>]) -> Result<(), &'static str> {
    let targets = jobs
        .ready
        .iter()
        .filter_map(|job| job.reaction.as_ref().map(|(_, result)| *result))
        .chain(jobs.links.iter().map(|link| link.result));
    let mut count = 0;
    for id in targets {
        if nodes.get(id).is_none_or(|n| n.kind != PROMISE) {
            return Err(INVALID);
        }
        count += 1;
    }
    if count != nodes.iter().filter(|n| n.kind == PROMISE).count() {
        return Err(INVALID);
    }
    Ok(())
}

pub(super) fn install<'s>(
    scope: &mut NativeScope<'s, '_>,
    jobs: &Queue<'_>,
    shells: &[Local<'s>],
    environments: &mut frames::bindings::Environments<'_, 's>,
) -> Result<(), NativeError> {
    for link in &jobs.links {
        let (yes, no) = match &link.kind {
            SubscriptionKind::Await(name, resume) => {
                let local = resolve(scope, name)?;
                resume.install(
                    scope,
                    shells,
                    local,
                    shells[link.parent],
                    shells[link.result],
                    environments,
                )?;
                continue;
            }
            SubscriptionKind::Handlers(yes, no) => (
                yes.map(|name| resolve(scope, name)).transpose()?,
                no.map(|name| resolve(scope, name)).transpose()?,
            ),
        };
        scope.with_turn_parts(|vm, _| {
            let promise = |id: usize| {
                vm.escape_scoped(shells[id])
                    .as_promise()
                    .expect("validated promise node")
            };
            let outcome = vm
                .register_promise_reactions(
                    promise(link.parent),
                    yes.map(|v| vm.escape_scoped(v)),
                    no.map(|v| vm.escape_scoped(v)),
                    PromiseCapability::bare(promise(link.result), None),
                    None,
                )
                .map_err(|error| {
                    crate::native_function::vm_to_native_error(vm, error, "checkpoint reaction")
                })?;
            debug_assert!(outcome.immediate_job.is_none());
            Ok::<_, NativeError>(())
        })?;
    }
    for job in &jobs.ready {
        let local = resolve(scope, job.name)?;
        if let Some((argument, result)) = &job.reaction {
            let argument = argument.materialize(scope, shells)?;
            if let Some(resume) = &job.resume {
                resume.install(
                    scope,
                    shells,
                    local,
                    argument,
                    shells[*result],
                    environments,
                )?;
            } else {
                scope.queue_checkpoint_reaction(local, argument, shells[*result])?;
            }
        } else {
            scope.queue_microtask(local, &[])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::data::{GlobalData, NULL, OBJECT, REFERENCE};
    use otter_gc::image_codec::ImageWriter;

    #[test]
    fn downstream_links_require_unique_targets_and_allowed_handlers() {
        let mut w = ImageWriter::new();
        w.u64(0);
        w.len(1);
        w.str("start");
        w.u8(1);
        w.u8(NULL);
        w.u8(REFERENCE);
        w.u32(0);
        w.len(1);
        w.u8(0);
        w.u8(1);
        w.str("recover");
        w.u8(REFERENCE);
        let target_offset = w.byte_len();
        w.u32(1);
        w.len(0);
        w.len(1);
        w.u8(0);
        w.str("out");
        w.u8(REFERENCE);
        w.u32(1);
        w.u8(PROMISE);
        w.u8(PROMISE);
        let mut bytes = w.into_bytes();
        let allowed = CheckpointBindings {
            reactions: &["start", "recover"],
            ..Default::default()
        };
        assert!(GlobalData::decode(&bytes, &["out"], allowed).is_ok());
        assert!(
            GlobalData::decode(
                &bytes,
                &["out"],
                CheckpointBindings {
                    callbacks: &["recover"],
                    reactions: &["start"],
                    ..Default::default()
                }
            )
            .is_err()
        );
        for end in 0..bytes.len() {
            assert!(GlobalData::decode(&bytes[..end], &["out"], allowed).is_err());
        }
        for target in [0_u32, 2, u32::MAX] {
            bytes[target_offset..target_offset + 4].copy_from_slice(&target.to_le_bytes());
            assert!(GlobalData::decode(&bytes, &["out"], allowed).is_err());
        }
    }

    #[test]
    fn pending_frame_mutations_preserve_reference_and_producer_invariants() {
        let mut w = ImageWriter::new();
        w.u64(0);
        w.len(1);
        w.str("start");
        w.u8(1);
        w.u8(NULL);
        w.u8(REFERENCE);
        w.u32(0);
        w.len(1);
        w.u8(2);
        w.str("work");
        w.str("source");
        w.str("layout");
        w.u32(0);
        w.u8(0);
        for _ in 0..2 {
            w.len(1);
            w.u8(REFERENCE);
            w.u32(0);
        }
        w.len(1); // lexical depth
        w.u32(0); // first lexical environment
        w.len(1);
        w.u8(REFERENCE);
        w.u32(0);
        w.u8(REFERENCE);
        w.u32(1);
        w.len(0);
        w.len(1);
        w.u8(0);
        w.str("out");
        w.u8(REFERENCE);
        w.u32(1);
        w.u8(PROMISE);
        w.u8(PROMISE);
        let mut bytes = w.into_bytes();
        let check = |data: &[u8]| {
            let Ok(graph) = GlobalData::decode(
                data,
                &["out"],
                CheckpointBindings {
                    reactions: &["start"],
                    resumes: &["work"],
                    ..Default::default()
                },
            ) else {
                return false;
            };
            assert_eq!(graph.nodes.len(), 2);
            assert!(graph.nodes.iter().all(|node| node.kind == PROMISE));
            assert_eq!(graph.jobs.links.len(), 1);
            let link = &graph.jobs.links[0];
            assert_eq!((link.parent, link.result), (0, 1));
            true
        };
        assert!(check(&bytes));
        for end in 0..bytes.len() {
            assert!(!check(&bytes[..end]));
        }
        for offset in 0..bytes.len() {
            for bit in 0..8 {
                bytes[offset] ^= 1 << bit;
                check(&bytes);
                bytes[offset] ^= 1 << bit;
            }
        }
    }

    #[test]
    fn result_nodes_require_one_native_producer() {
        for (count, kind, valid) in [
            (0, PROMISE, false),
            (1, OBJECT, false),
            (2, PROMISE, false),
            (1, PROMISE, true),
        ] {
            let mut w = ImageWriter::new();
            w.u64(0);
            w.len(count);
            for _ in 0..count {
                w.str("fn");
                w.u8(1);
                w.u8(NULL);
                w.u8(REFERENCE);
                w.u32(0);
            }
            for _ in 0..count {
                w.len(0);
            }
            w.len(1);
            w.u8(0);
            w.str("out");
            w.u8(REFERENCE);
            w.u32(0);
            w.u8(kind);
            if kind == OBJECT {
                w.len(0);
            }
            let bytes = w.into_bytes();
            assert_eq!(
                GlobalData::decode(
                    &bytes,
                    &["out"],
                    CheckpointBindings {
                        reactions: &["fn"],
                        ..Default::default()
                    }
                )
                .is_ok(),
                valid
            );
        }
    }
}
