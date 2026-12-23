//! The unmodified-RegExp protocol.
//!
//! RegExp built-ins observe their receiver through `exec`, the flag getters,
//! `constructor`, `@@species` and `lastIndex`. While a receiver and its
//! realm's `%RegExp.prototype%` are exactly as bootstrap left them, those
//! reads have known answers, so the built-ins run the matcher directly
//! instead of building and re-reading match arrays.
//!
//! # Contents
//! - [`RegExpProtocolProof`] — per-realm record that the prototype is built-in.
//! - [`Interpreter::is_pristine_regexp`] — a receiver qualifies;
//!   [`Interpreter::is_pristine_regexp_proved`] without taking the proof.
//! - [`Interpreter::regexp_species_is_builtin`] — `@@split`'s species read.
//! - [`exec_without_result`] — `RegExpBuiltinExec` reporting only success.
//! - [`exec_direct`] — `RegExpBuiltinExec` of a directly called original
//!   `exec` or `test`, without a frame, allocating nothing before a hit.
//! - [`exec_leaf`] — the generated methods and a checked reduction of
//!   nonescaping capture lengths without a result allocation.
//! - [`split`] — `@@split` with the receiver's own matcher as the splitter.
//! - [`replace()`] — `@@replace` as one splice of subject and template runs.
//! - [`match_pristine`] / [`search`] — `@@match` and `@@search`, matched
//!   in place.
//!
//! # Invariants
//! - The proof is the prototype-chain validity cell of `%RegExp.prototype%`,
//!   taken after verifying `exec`, the flag getters, `constructor` and the
//!   symbol methods are the built-ins. Any write to the prototype (a value,
//!   an accessor, its key set or `[[Prototype]]`) retires the cell, and the
//!   next use verifies again.
//! - A receiver qualifies with no own property beside `lastIndex`, no
//!   `[[Prototype]]` override, and a writable `lastIndex` holding a
//!   non-negative int32: reading and writing it can then run no user code.
//! - Fast bodies are observably the spec algorithms for such a receiver,
//!   including `lastIndex` writes and the legacy RegExp statics.
//! - Whole-subject literal tests know their only capture range from the
//!   input length. They can commit directly without a scratch capture bank.
//! - Replacement string borrows end before callbacks or VM allocation.
//!
//! # See also
//! - [`crate::regexp_prototype`] — the general spec ladders.

mod matching;
mod replace;

pub(crate) use matching::{match_pristine, search};
pub(crate) use replace::{delete_length_leaf, replace, replace_direct};

use std::sync::Arc;

use smallvec::SmallVec;

use crate::object::prototype_validity::PrototypeValidity;
use crate::object::{self, ShapeState};
use crate::runtime_cx::{NativeCtx, NativeScope};
use crate::{Interpreter, Local, NativeError, Value};

/// Per-realm proof about `%RegExp.prototype%`, valid while its cell is.
#[derive(Debug, Clone)]
pub(crate) struct RegExpProtocolProof {
    validity: Arc<PrototypeValidity>,
    builtin: bool,
}

impl Interpreter {
    /// Whether `receiver` is a RegExp whose observable protocol is the
    /// built-in one. May allocate the prototype's instance root once.
    pub(crate) fn is_pristine_regexp(&mut self, receiver: Value) -> bool {
        let Some(regexp) = receiver.as_regexp() else {
            return false;
        };
        let heap = &self.gc_heap;
        let plain = regexp.expando(heap).is_none()
            && regexp.prototype_override(heap).is_none()
            && regexp.last_index_writable(heap)
            && regexp
                .last_index_value(heap)
                .as_i32()
                .is_some_and(|index| index >= 0);
        plain && self.regexp_prototype_is_builtin()
    }

    /// [`Self::is_pristine_regexp`] against the realm's current proof only:
    /// never allocates or collects, and answers `false` when the proof must
    /// first be taken.
    pub(crate) fn is_pristine_regexp_proved(&self, receiver: Value) -> bool {
        let Some(regexp) = receiver.as_regexp() else {
            return false;
        };
        let heap = &self.gc_heap;
        regexp.expando(heap).is_none()
            && regexp.prototype_override(heap).is_none()
            && regexp.last_index_writable(heap)
            && regexp
                .last_index_value(heap)
                .as_i32()
                .is_some_and(|index| index >= 0)
            && self
                .realm_intrinsics
                .regexp_protocol
                .as_ref()
                .is_some_and(|proof| proof.builtin && proof.validity.is_valid())
    }

    /// Whether `%RegExp%[@@species]` is still the built-in accessor, so
    /// `SpeciesConstructor(rx, %RegExp%)` of a pristine receiver is `%RegExp%`.
    pub(crate) fn regexp_species_is_builtin(&self) -> bool {
        let Some(prototype) = self.realm_intrinsics.regexp_prototype() else {
            return false;
        };
        let heap = &self.gc_heap;
        let object::PropertyLookup::Data { value, .. } =
            object::lookup_own(prototype, heap, "constructor")
        else {
            return false;
        };
        let Some(constructor) = value.as_native_function() else {
            return false;
        };
        constructor.ptr_eq(&self.realm_intrinsics.regexp_constructor.get())
            && crate::realm_intrinsics::own_species_getter(constructor, heap)
                .is_some_and(|getter| getter.ptr_eq(&self.realm_intrinsics.regexp_species.get()))
    }

    fn regexp_prototype_is_builtin(&mut self) -> bool {
        if let Some(proof) = &self.realm_intrinsics.regexp_protocol
            && proof.validity.is_valid()
        {
            return proof.builtin;
        }
        let Some(prototype) = self.realm_intrinsics.regexp_prototype() else {
            return false;
        };
        // An instance root gives the prototype its prototype role, whose
        // writes retire the proofs taken over it.
        if self
            .object_root(
                Some(prototype),
                object::DEFAULT_INLINE_CAPACITY,
                ShapeState::ORDINARY,
            )
            .is_err()
        {
            return false;
        }
        let Some(prototype) = self.realm_intrinsics.regexp_prototype() else {
            return false;
        };
        let Some(validity) = object::prototype_validity::chain_validity(prototype, &self.gc_heap)
        else {
            return false;
        };
        let builtin = crate::bootstrap_regexp::prototype_is_builtin(
            prototype,
            &self.gc_heap,
            &self.well_known_symbols,
        );
        self.realm_intrinsics.regexp_protocol = Some(RegExpProtocolProof { validity, builtin });
        builtin
    }
}

/// `RegExpBuiltinExec(R, S)` for a pristine `receiver`, reporting only
/// whether it matched: the `lastIndex` protocol and the legacy statics are
/// exact, and no match array is built.
pub(crate) fn exec_without_result(
    scope: &mut NativeScope<'_, '_>,
    receiver: Local<'_>,
    input: Local<'_>,
) -> Result<bool, NativeError> {
    let receiver_value = scope.raw(receiver);
    let input_value = scope.raw(input);
    let heap = scope.context().heap();
    let (Some(regexp), Some(text)) = (receiver_value.as_regexp(), input_value.as_string(heap))
    else {
        return Err(NativeError::TypeError {
            name: "RegExpBuiltinExec",
            reason: "pristine receiver and subject roots".to_string(),
        });
    };
    let flags = regexp.flags(heap);
    let tracks_last_index = flags.global || flags.sticky;
    let start = if tracks_last_index {
        regexp.last_index(heap) as usize
    } else {
        0
    };
    if start > text.len() as usize {
        regexp.set_last_index(heap, 0);
        return Ok(false);
    }
    // Flatten a rope once so this and every later match of a `/g` loop read
    // the subject in place at its stored width; a failure only costs speed.
    let _ = text.flatten_in_place(scope.context().heap_mut());
    let regexp = scope
        .raw(receiver)
        .as_regexp()
        .expect("pristine receiver stays a RegExp");
    let text = scope
        .raw(input)
        .as_string(scope.context().heap())
        .expect("subject root stays a string");
    let context = scope.context();
    let search = context.regex_search();
    let heap = context.heap();
    let execution =
        text.with_code_units(heap, |units| regexp.find_one(heap, units, start, &search));
    let matched = crate::regexp::finish_execution(scope.context(), execution)?;
    // Charging the work cannot run JavaScript but re-reads the roots anyway.
    let regexp = scope
        .raw(receiver)
        .as_regexp()
        .expect("pristine receiver stays a RegExp");
    let heap = scope.context().heap();
    let Some(matched) = matched else {
        if tracks_last_index {
            regexp.set_last_index(heap, 0);
        }
        return Ok(false);
    };
    if tracks_last_index {
        regexp.set_last_index(heap, matched.range.end as u32);
    }
    if regexp.legacy_features_enabled(heap) {
        let subject = scope.raw(input);
        scope.with_turn_parts(|interp, _| {
            interp.regexp_legacy.record_match(
                subject,
                matched.range.clone(),
                matched.captures().iter(),
            );
        });
    }
    Ok(true)
}

/// What a direct `exec` or `test` produced without a native frame.
pub(crate) enum DirectExec {
    /// The call completed with this value.
    Done(Value),
    /// `exec` matched: the match array remains to be built from the offsets,
    /// which go back to [`Interpreter::recycle_match_offsets`] once used.
    Matched(crate::regexp::engine::MatchOffsets),
}

impl Interpreter {
    /// Hand the offsets buffer of a direct match back for the next one.
    pub(crate) fn recycle_match_offsets(&mut self, offsets: crate::regexp::engine::MatchOffsets) {
        self.regexp_offsets = offsets.0;
    }
}

/// `RegExpBuiltinExec(R, S)` for a RegExp `receiver` whose `lastIndex` is a
/// writable non-negative int32 (so reading, coercing and writing it run no
/// user code) and a string `input`, as far as it goes without allocating.
/// A miss and every `test` complete; an `exec` hit returns its record after
/// the `lastIndex` write and the legacy statics. `None` when either operand
/// needs the general ladder, or the subject is a rope: the general ladder
/// flattens it in place once, and every later match reads it at its stored
/// width. The match neither allocates nor collects.
pub(crate) fn exec_direct(
    interp: &mut Interpreter,
    receiver: Value,
    input: Value,
    test: bool,
) -> Option<Result<DirectExec, crate::VmError>> {
    let regexp = receiver.as_regexp()?;
    let text = input.as_string(&interp.gc_heap)?.handle();
    // One read of the RegExp body decides admission and the start.
    let state = regexp.exec_state(&interp.gc_heap);
    let last_index = state.last_index.as_i32()?;
    if last_index < 0 || !state.last_index_writable {
        return None;
    }
    // `test` reads the receiver's `exec`: only the untouched built-in
    // protocol has a known answer.
    if test && (state.jit_guard_flags != 0 || !interp.regexp_protocol_proved()) {
        return None;
    }
    let tracks_last_index = state.flags.global || state.flags.sticky;
    let start = if tracks_last_index {
        last_index as usize
    } else {
        0
    };
    let missed = if test {
        Value::boolean(false)
    } else {
        Value::NULL
    };
    let mut offsets = std::mem::take(&mut interp.regexp_offsets);
    let execution = {
        let heap = &interp.gc_heap;
        let Some(units) = crate::string::gc_body::contiguous_code_units(heap, text) else {
            interp.regexp_offsets = offsets;
            return None;
        };
        if start > units.len() {
            interp.regexp_offsets = offsets;
            regexp.set_last_index(heap, 0);
            return Some(Ok(DirectExec::Done(missed)));
        }
        let search = interp.regex_search();
        regexp.find_first_offsets(heap, units, start, &search, &mut offsets)
    };
    let offsets = crate::regexp::engine::MatchOffsets(offsets);
    if let Err(error) = interp.charge_regex_backtrack_steps(execution.steps) {
        interp.recycle_match_offsets(offsets);
        return Some(Err(error));
    }
    let Ok(matched) = execution.result else {
        interp.recycle_match_offsets(offsets);
        return Some(Err(interp.err_budget(
            "work budget exceeded in a regular expression search".into(),
        )));
    };
    let heap = &interp.gc_heap;
    if !matched {
        if tracks_last_index {
            regexp.set_last_index(heap, 0);
        }
        interp.recycle_match_offsets(offsets);
        return Some(Ok(DirectExec::Done(missed)));
    }
    if tracks_last_index {
        regexp.set_last_index(heap, offsets.range().end as u32);
    }
    if state.legacy_features_enabled {
        interp.regexp_legacy.record_offsets(input, &offsets);
    }
    Some(Ok(if test {
        interp.recycle_match_offsets(offsets);
        DirectExec::Done(Value::boolean(true))
    } else {
        DirectExec::Matched(offsets)
    }))
}

impl Interpreter {
    /// Whether the realm's `%RegExp.prototype%` protocol is proved built-in
    /// by a proof already taken, without taking one.
    fn regexp_protocol_proved(&self) -> bool {
        self.realm_intrinsics
            .regexp_protocol
            .as_ref()
            .is_some_and(|proof| proof.builtin && proof.validity.is_valid())
    }
}

/// The realm's original `exec` or `test` for generated code's leaf entry.
/// A proved reduction can also consume `exec` as the sum of the match's
/// participating capture lengths, with zero for a miss. No frame, handle
/// scope, collection, or copy of the match: the slots are read in place
/// from the isolate's matcher scratch. `None`, before any observable
/// effect, when the operands need the general ladder ([`exec_direct`]'s
/// terms), when `test` cannot
/// prove the receiver reads the built-in `exec`, when `exec` builds
/// indices or named groups, or when the match layout or nursery room is
/// unavailable. Enforced work policies use the committed entry, whose
/// checkpoint can reject or rotate a slice before allocating the result.
/// For an observing policy, the allocation probe precedes the work charge,
/// the `lastIndex` write and the legacy statics.
pub(crate) fn exec_leaf<const TEST: bool, const CAPTURE_LENGTHS: bool>(
    interp: &mut Interpreter,
    receiver: Value,
    input: Value,
) -> Option<Value> {
    const { assert!(!(TEST && CAPTURE_LENGTHS)) };
    if interp.work_budget.enforces_on_exceedance() {
        return None;
    }
    let regexp = receiver.as_regexp()?;
    let text = input.as_string(&interp.gc_heap)?.handle();
    let state = regexp.exec_state(&interp.gc_heap);
    let last_index = state.last_index.as_i32()?;
    if last_index < 0 || !state.last_index_writable {
        return None;
    }
    // `test` reads the receiver's `exec`: only the untouched built-in
    // protocol has a known answer. An `exec` with match indices builds
    // its array on the general path.
    if TEST {
        if state.jit_guard_flags != 0 || !interp.regexp_protocol_proved() {
            return None;
        }
    } else if !CAPTURE_LENGTHS && state.flags.has_indices {
        return None;
    }
    let tracks_last_index = state.flags.global || state.flags.sticky;
    let start = if tracks_last_index {
        last_index as usize
    } else {
        0
    };
    let missed = if CAPTURE_LENGTHS {
        Value::number_i32(0)
    } else if TEST {
        Value::boolean(false)
    } else {
        Value::NULL
    };
    // SAFETY: the pattern record is shared, never moves, and the body keeps
    // it alive; nothing here collects.
    let regex = unsafe { &*regexp.regex_ptr(&interp.gc_heap) };
    if !TEST && !CAPTURE_LENGTHS && regex.has_named_groups() {
        return None;
    }
    let (source, result, steps) = {
        let heap = &interp.gc_heap;
        let (source, units) = if TEST || CAPTURE_LENGTHS {
            (
                None,
                crate::string::gc_body::contiguous_code_units(heap, text)?,
            )
        } else {
            let (source, units) = crate::string::gc_body::SubstringSource::with_units(heap, text)?;
            (Some(source), units)
        };
        if start > units.len() {
            regexp.set_last_index(heap, 0);
            return Some(missed);
        }
        if TEST
            && let crate::string::CodeUnits::Latin1(bytes) = units
            && let Some((hit, steps)) = regex.test_whole_latin1(bytes, start)
        {
            let end = bytes.len();
            interp.charge_regex_backtrack_steps(steps).ok()?;
            if tracks_last_index {
                regexp.set_last_index(&interp.gc_heap, if hit { end as u32 } else { 0 });
            }
            if hit && state.legacy_features_enabled {
                interp
                    .regexp_legacy
                    .record_match(input, 0..end, std::iter::empty());
            }
            return Some(Value::boolean(hit));
        }
        let scratch = interp.regex_scratch.get_mut();
        let (result, steps) = match units {
            crate::string::CodeUnits::Latin1(bytes) => {
                regex.search_first(bytes, start, state.flags.sticky, u64::MAX, scratch)
            }
            crate::string::CodeUnits::Utf16(units) => {
                regex.search_first(units, start, state.flags.sticky, u64::MAX, scratch)
            }
        };
        (source, result, steps)
    };
    let matched = result.ok()?;
    let result = if !matched {
        missed
    } else if TEST {
        Value::boolean(true)
    } else if CAPTURE_LENGTHS {
        let slots = interp.regex_scratch.get_mut().last_match(regex);
        let groups = slots.groups();
        let sum = slots.capture_length_i32()?;
        interp.charge_native_loop_work(groups as u64).ok()?;
        Value::number_i32(sum)
    } else {
        let shape = interp.cached_regexp_match_shape()?;
        let slots = interp.regex_scratch.get_mut().last_match(regex);
        crate::regexp_result::carve_match_result(
            &mut interp.gc_heap,
            &source?,
            shape,
            input,
            slots,
        )?
    };
    interp.charge_regex_backtrack_steps(steps).ok()?;
    if !matched {
        if tracks_last_index {
            regexp.set_last_index(&interp.gc_heap, 0);
        }
        return Some(result);
    }
    let slots = interp.regex_scratch.get_mut().last_match(regex);
    if tracks_last_index {
        regexp.set_last_index(&interp.gc_heap, slots.range().end as u32);
    }
    if state.legacy_features_enabled {
        interp.regexp_legacy.record_slots(input, slots);
    }
    interp.regex_scratch.get_mut().release_oversized();
    Some(result)
}

/// `ToUint32(limit)` for a limit whose conversion runs no user code.
pub(crate) fn plain_split_limit(limit: Value) -> Option<u32> {
    if limit.is_undefined() {
        return Some(u32::MAX);
    }
    let limit = limit.as_number()?.as_f64();
    Some(if limit.is_finite() {
        limit.trunc().rem_euclid(4_294_967_296.0) as u32
    } else {
        0
    })
}

/// `RegExp.prototype[@@split]` for a pristine receiver whose species is
/// `%RegExp%`. The spec's splitter is a sticky copy of the receiver probed at
/// every position; the leftmost match at or after a position is exactly the
/// first position where that probe succeeds, so one search finds each piece.
/// The legacy statics end at the last successful probe, as the splitter's
/// own `exec`s leave them.
pub(crate) fn split(
    ctx: &mut NativeCtx<'_>,
    receiver: Value,
    input: Value,
    limit: u32,
) -> Result<Value, NativeError> {
    use crate::regexp::engine::NO_OFFSET;
    ctx.scope(|mut scope| {
        let receiver = scope.value(receiver);
        let input = scope.value(input);
        scope
            .raw(input)
            .as_string(scope.context().heap())
            .expect("split subject is a string")
            .flatten_in_place(scope.context().heap_mut())?;
        let regexp = scope.raw(receiver).as_regexp().expect("pristine RegExp");
        let subject = scope
            .raw(input)
            .as_string(scope.context().heap())
            .expect("split subject is a string");
        let flags = regexp.flags(scope.context().heap());
        let unicode = flags.unicode || flags.unicode_sets;
        let size = subject.len() as usize;
        // Every piece is found before any exists: a piece is a subject range,
        // or `None` for a capture that did not participate.
        let mut pieces: SmallVec<[Option<(u32, u32)>; 16]> = SmallVec::new();
        let mut offsets = std::mem::take(&mut scope.context().interp_mut().regexp_offsets);
        let mut last: Vec<u32> = Vec::new();
        let context = scope.context();
        let search = context.regex_search();
        let heap = context.heap();
        let mut steps = 0u64;
        let outcome: Result<(), crate::regexp::engine::ExecError> =
            subject.with_code_units(heap, |units| {
                let mut find = |at: usize, offsets: &mut Vec<u32>| {
                    let execution = regexp.find_first_offsets(heap, units, at, &search, offsets);
                    steps += execution.steps;
                    execution.result
                };
                // §22.2.7.3 AdvanceStringIndex over the subject's stored units.
                let advance = |at: usize| {
                    let pair = unicode
                        && units
                            .get(at)
                            .is_some_and(|unit| (0xD800..0xDC00).contains(&unit))
                        && units
                            .get(at + 1)
                            .is_some_and(|unit| (0xDC00..0xE000).contains(&unit));
                    at + if pair { 2 } else { 1 }
                };
                if limit == 0 {
                    return Ok(());
                }
                if size == 0 {
                    if find(0, &mut offsets)? && offsets[0] == 0 {
                        last.clone_from(&offsets);
                    } else {
                        pieces.push(Some((0, 0)));
                    }
                    return Ok(());
                }
                let full =
                    |pieces: &SmallVec<[Option<(u32, u32)>; 16]>| pieces.len() as u32 == limit;
                let (mut p, mut q) = (0usize, 0usize);
                while q < size {
                    if !find(q, &mut offsets)? {
                        if flags.sticky {
                            q = advance(q);
                            continue;
                        }
                        break;
                    }
                    let start = offsets[0] as usize;
                    if start >= size {
                        break;
                    }
                    q = start;
                    let end = (offsets[1] as usize).min(size);
                    last.clone_from(&offsets);
                    if end == p {
                        q = advance(q);
                        continue;
                    }
                    pieces.push(Some((p as u32, q as u32)));
                    if full(&pieces) {
                        return Ok(());
                    }
                    p = end;
                    for capture in offsets[2..].as_chunks::<2>().0 {
                        pieces.push((capture[0] != NO_OFFSET).then_some((capture[0], capture[1])));
                        if full(&pieces) {
                            return Ok(());
                        }
                    }
                    q = p;
                }
                pieces.push(Some((p as u32, size as u32)));
                Ok(())
            });
        scope.context().interp_mut().regexp_offsets = offsets;
        scope.context().charge_regex_backtrack_steps(steps)?;
        outcome.map_err(|_| NativeError::BudgetExceeded {
            reason: "work budget exceeded in a regular expression search".to_string(),
        })?;
        if !last.is_empty() {
            // The built-in splitter is constructed with %RegExp% as new.target.
            // Its match updates legacy statics even for a legacy-disabled source.
            let subject = scope.raw(input);
            let matched = crate::regexp::engine::MatchOffsets(last);
            scope.with_turn_parts(|interp, _| {
                interp.regexp_legacy.record_offsets(subject, &matched)
            });
        }
        let mut locals = SmallVec::<[Local<'_>; 16]>::with_capacity(pieces.len());
        for piece in pieces {
            locals.push(match piece {
                Some((start, end)) => slice(&mut scope, input, start as usize..end as usize)?,
                None => scope.undefined(),
            });
        }
        let array = scope.array_from(&locals)?;
        Ok(scope.finish(array))
    })
}

fn slice<'scope>(
    scope: &mut NativeScope<'scope, '_>,
    input: Local<'_>,
    range: std::ops::Range<usize>,
) -> Result<Local<'scope>, NativeError> {
    let string = scope
        .raw(input)
        .as_string(scope.context().heap())
        .expect("split subject is a string");
    let start = u32::try_from(range.start).expect("string offsets fit u32");
    let length = u32::try_from(range.len()).expect("string offsets fit u32");
    let piece = string.slice(start, length, scope.context().heap_mut())?;
    Ok(scope.value(Value::string(piece)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::string::JsString;

    fn regexp(vm: &mut Interpreter, pattern: &str, flags: &str) -> Value {
        let units: Vec<u16> = pattern.encode_utf16().collect();
        let regexp = crate::regexp::JsRegExp::compile_cached(
            &mut vm.gc_heap,
            &mut vm.regex_compile_cache,
            &units,
            flags,
        )
        .expect("fixture pattern");
        Value::regexp(regexp)
    }

    fn done(result: Option<Result<DirectExec, crate::VmError>>) -> Option<Value> {
        match result {
            Some(Ok(DirectExec::Done(value))) => Some(value),
            _ => None,
        }
    }

    #[test]
    fn direct_exec_completes_misses_tests_and_global_last_index_without_allocating() {
        let mut vm = Interpreter::new().expect("fixture interpreter");
        vm.gc_heap.set_gc_stress(0, false);
        let subject = Value::string(JsString::from_str("xbaxba", &mut vm.gc_heap).unwrap());
        let plain = regexp(&mut vm, "^ba", "");
        assert_eq!(
            done(exec_direct(&mut vm, plain, subject, false)),
            Some(Value::NULL)
        );
        // `test` reads `exec`: it completes directly only under the realm's
        // proof of the built-in protocol, which the general ladder takes.
        assert!(exec_direct(&mut vm, plain, subject, true).is_none());
        assert!(vm.is_pristine_regexp(plain));
        assert_eq!(
            done(exec_direct(&mut vm, plain, subject, true)),
            Some(Value::boolean(false))
        );
        let global = regexp(&mut vm, "ba", "g");
        assert_eq!(
            done(exec_direct(&mut vm, global, subject, true)),
            Some(Value::boolean(true))
        );
        assert_eq!(global.as_regexp().unwrap().last_index(&vm.gc_heap), 3);
        // An exec hit leaves the array to its caller, after the lastIndex write.
        match exec_direct(&mut vm, global, subject, false) {
            Some(Ok(DirectExec::Matched(matched))) => {
                assert_eq!(matched.range(), 4..6);
                vm.recycle_match_offsets(matched);
            }
            _ => panic!("a hit returns its record"),
        }
        assert_eq!(global.as_regexp().unwrap().last_index(&vm.gc_heap), 6);
        assert_eq!(
            done(exec_direct(&mut vm, global, subject, false)),
            Some(Value::NULL)
        );
        assert_eq!(global.as_regexp().unwrap().last_index(&vm.gc_heap), 0);
    }

    #[test]
    fn direct_exec_declines_operands_that_need_the_general_ladder() {
        let mut vm = Interpreter::new().expect("fixture interpreter");
        vm.gc_heap.set_gc_stress(0, false);
        let subject = Value::string(JsString::from_str("aaa", &mut vm.gc_heap).unwrap());
        let re = regexp(&mut vm, "a", "g");
        // A non-string subject and a non-RegExp receiver.
        assert!(exec_direct(&mut vm, re, Value::number_i32(1), false).is_none());
        assert!(exec_direct(&mut vm, subject, subject, false).is_none());
        // A lastIndex that is not a non-negative int32 needs its coercion.
        re.as_regexp()
            .unwrap()
            .set_last_index_value(&mut vm.gc_heap, Value::number_f64(1.5));
        assert!(exec_direct(&mut vm, re, subject, false).is_none());
        re.as_regexp()
            .unwrap()
            .set_last_index_value(&mut vm.gc_heap, Value::number_i32(-1));
        assert!(exec_direct(&mut vm, re, subject, false).is_none());
    }
}
