//! RegExp replacement as a splice of subject and template runs.
//!
//! # Contents
//! - [`replace()`] — `@@replace` of a pristine receiver: matches visited in
//!   place, the result described as runs of the subject and the template and
//!   built with one exact-size allocation.
//! - [`replace_direct`] — the same core with no native frame or handle
//!   scope, for generated code and the String method's own fast path.
//! - [`delete_length_leaf`] — the observed length without constructing runs.
//! - `edits` stores compact ranges for a plain replacement.
//! - Complete literals feed the edit plan directly, without match scratch.
//! - `template` parses GetSubstitution once, then applies it to each match.
//! - The functional replacer path: matches collected before any callback,
//!   callback results assembled in an owned width-preserving buffer.
//!
//! # Invariants
//! - A string borrow never spans JavaScript, VM allocation or result publication.
//! - No match leaves the subject itself as the result: nothing is allocated.
//! - Runs are offsets into the rooted subject and template, so a collection
//!   during the result allocation moves nothing they describe.
//! - Match records and the output buffer own their data across callbacks.
//! - Every callback argument and subject is held in a native handle scope.
//! - Substitution order, `lastIndex`, legacy statics and abrupt completion
//!   remain observable exactly as the spec ladder leaves them.
//!
//! # See also
//! - `super` owns the pristine receiver proof and shared substring builder.
//! - `crate::string::gc_body::splice_string_body` builds the result.
//! - `crate::regexp_prototype` owns the general replacement protocol.

use smallvec::SmallVec;

use crate::regexp::engine::MatchStream;
use crate::runtime_cx::{NativeCtx, NativeScope};
use crate::string::CodeUnits;
use crate::string::gc_body::{SpliceRun, SpliceRuns, SubstringSource, splice_string_body};
use crate::{Local, NativeError, Value};

use super::slice;

mod edits;
mod template;

#[cfg(test)]
#[path = "replace_tests.rs"]
mod tests;

const NAME: &str = "RegExp.prototype[@@replace]";

/// Splice source index of the subject.
const SUBJECT: u8 = 0;
/// Splice source index of the replacement template.
const TEMPLATE: u8 = 1;

/// Longest string `@@replace` builds before reporting a RangeError.
const MAX_STRING_UNITS: usize = 1 << 29;

/// `RegExp.prototype[@@replace]` for a pristine, non-sticky receiver after
/// subject and replacement coercion. Matches precede every replacer call.
pub(crate) fn replace(
    ctx: &mut NativeCtx<'_>,
    receiver: Value,
    input: Value,
    replacement: Value,
    functional: bool,
) -> Result<Value, NativeError> {
    if functional {
        return replace_functional(ctx, receiver, input, replacement);
    }
    ctx.scope(|mut scope| {
        let receiver = scope.value(receiver);
        let input = scope.value(input);
        let template = scope.value(replacement);
        for string in [input, template] {
            scope
                .raw(string)
                .as_string(scope.context().heap())
                .expect("replace operand is a string")
                .flatten_in_place(scope.context().heap_mut())?;
        }
        let (receiver_value, input_value, template_value) =
            (scope.raw(receiver), scope.raw(input), scope.raw(template));
        let interp = scope.context().interp_mut();
        let result = match replace_direct(interp, receiver_value, input_value, template_value) {
            Some(Ok(result)) => result,
            Some(Err(error)) => {
                return Err(crate::native_function::vm_to_native_error(
                    interp, error, NAME,
                ));
            }
            // An unexpected representation or receiver still goes to the main error path.
            None => return Err(invalid_length()),
        };
        let result = scope.value(result);
        Ok(scope.finish(result))
    })
}

/// `RegExp.prototype[@@replace]` with the string `template` of a `receiver`
/// the caller proved pristine and non-sticky, over the string `input`,
/// without a native frame or handle scope. `None`, before any observable
/// effect when the receiver is sticky or either string is not contiguous.
/// An oversized result raises RangeError here. Only the result allocation
/// can collect, and it roots both strings itself.
pub(crate) fn replace_direct(
    interp: &mut crate::Interpreter,
    receiver: Value,
    input: Value,
    template: Value,
) -> Option<Result<Value, crate::VmError>> {
    let regexp = receiver.as_regexp()?;
    let heap = &interp.gc_heap;
    let flags = regexp.flags(heap);
    if flags.sticky {
        return None;
    }
    let subject = input.as_string(heap)?.handle();
    let replacement = template.as_string(heap)?.handle();
    let step_limit = interp.synchronous_work_limit();
    let regex = regexp.regex(heap);
    let (mut sources, mut plan, size, next, steps, outcome) =
        SubstringSource::with_units(heap, subject, |subject, units| {
            SubstringSource::with_units(heap, replacement, |replacement, template| {
                if flags.global {
                    regexp.set_last_index(heap, 0);
                }
                let size = units.len();
                let max_matches = if flags.global { usize::MAX } else { 1 };
                let mut next = 0usize;
                let mut plan = if template.contains(u16::from(b'$')) {
                    ReplacementPlan::Expanded(SmallVec::new())
                } else {
                    ReplacementPlan::Plain(edits::Edits::new(size, template.len()))
                };
                let (steps, outcome) = match &mut plan {
                    ReplacementPlan::Plain(edits) => scan_plain(
                        regex,
                        units,
                        flags.global,
                        step_limit,
                        interp.regex_scratch.get_mut(),
                        |range| edits.push(range),
                    ),
                    ReplacementPlan::Expanded(runs) => {
                        let names = regex.group_names();
                        let scratch = std::mem::take(interp.regex_scratch.get_mut());
                        let mut expansion = None;
                        let mut stream =
                            MatchStream::new(regex, units, 0, false, step_limit, scratch);
                        let mut found = 0;
                        let mut outcome = Ok(LastMatch::Missing);
                        while found < max_matches {
                            let slots = match stream.next() {
                                None => break,
                                Some(Err(error)) => {
                                    outcome = Err(error);
                                    break;
                                }
                                Some(Ok(slots)) => slots,
                            };
                            found += 1;
                            outcome = Ok(LastMatch::Captured);
                            let range = slots.range();
                            debug_assert!(
                                range.start >= next,
                                "match stream advances past its last range"
                            );
                            if range.start > next {
                                runs.push(run(SUBJECT, next..range.start));
                            }
                            expansion
                                .get_or_insert_with(|| {
                                    template::Expansion::parse(template, slots.groups() - 1, names)
                                })
                                .append(runs, size, slots);
                            next = range.end;
                        }
                        let (scratch, steps) = stream.finish();
                        *interp.regex_scratch.get_mut() = scratch;
                        (steps, outcome)
                    }
                };
                (
                    [subject.span(), replacement.span()],
                    plan,
                    size,
                    next,
                    steps,
                    outcome,
                )
            })
        })??;
    if let Err(error) = interp.charge_regex_backtrack_steps(steps) {
        return Some(Err(error));
    }
    let Ok(last) = outcome else {
        return Some(Err(interp.err_budget(
            "work budget exceeded in a regular expression search".into(),
        )));
    };
    if matches!(last, LastMatch::Missing) {
        return Some(Ok(input));
    }
    let total = match &mut plan {
        ReplacementPlan::Plain(edits) => edits.length(),
        ReplacementPlan::Expanded(runs) => {
            if next < size {
                runs.push(run(SUBJECT, next..size));
            }
            runs.iter().map(|run| run.len as usize).sum()
        }
    };
    commit_legacy(interp, regexp, input, last);
    interp.regex_scratch.get_mut().release_oversized();
    if total > MAX_STRING_UNITS {
        return Some(Err(interp.err_range("Invalid string length".into())));
    }
    let runs = match &plan {
        ReplacementPlan::Plain(edits) if edits.is_unchanged() => return Some(Ok(input)),
        ReplacementPlan::Plain(edits) => SpliceRuns::Repeat(edits.ranges()),
        ReplacementPlan::Expanded(runs) => SpliceRuns::Explicit(runs),
    };
    let result = splice_string_body(&mut interp.gc_heap, &mut sources, runs, &mut |_| {});
    Some(result.map(Value::string_gc).map_err(crate::VmError::from))
}

/// Compute the length of a proved RegExp replacement with an empty string.
/// No actual result string or edit list is needed, and a refusal precedes
/// the observable lastIndex and legacy state writes.
pub(crate) fn delete_length_leaf(
    interp: &mut crate::Interpreter,
    receiver: Value,
    input: Value,
) -> Option<Value> {
    if interp.work_budget.enforces_on_exceedance() || !interp.is_pristine_regexp_proved(receiver) {
        return None;
    }
    let regexp = receiver.as_regexp()?;
    let flags = regexp.flags(&interp.gc_heap);
    if flags.sticky {
        return None;
    }
    let subject = input.as_string(&interp.gc_heap)?.handle();
    let limit = interp.synchronous_work_limit();
    let regex = regexp.regex(&interp.gc_heap);
    let (length, steps, result) =
        SubstringSource::with_units(&interp.gc_heap, subject, |_, units| {
            let mut deleted = 0;
            let (steps, result) = scan_plain(
                regex,
                units,
                flags.global,
                limit,
                interp.regex_scratch.get_mut(),
                |range| deleted += range.len(),
            );
            (units.len() - deleted, steps, result)
        })?;
    let last = result.ok()?;
    interp.charge_regex_backtrack_steps(steps).ok()?;
    if flags.global {
        regexp.set_last_index(&interp.gc_heap, 0);
    }
    commit_legacy(interp, regexp, input, last);
    interp.regex_scratch.get_mut().release_oversized();
    Some(Value::number_i32(length as i32))
}

enum LastMatch {
    Missing,
    Literal(std::ops::Range<usize>),
    Captured,
}

/// Scan a plain replacement with no substitutions. A first match uses
/// the one-shot API. A global match visits each range with reusable scratch.
fn scan_plain(
    regex: &crate::regexp::engine::Regex,
    units: CodeUnits<'_>,
    global: bool,
    step_limit: u64,
    scratch: &mut otter_regex::MatchScratch,
    mut visit: impl FnMut(std::ops::Range<usize>),
) -> (u64, Result<LastMatch, otter_regex::ExecError>) {
    if !global {
        let (result, steps) = match units {
            CodeUnits::Latin1(bytes) => regex.search_first(bytes, 0, false, step_limit, scratch),
            CodeUnits::Utf16(units) => regex.search_first(units, 0, false, step_limit, scratch),
        };
        return (
            steps,
            result.map(|found| {
                if found {
                    visit(scratch.last_match().range());
                    LastMatch::Captured
                } else {
                    LastMatch::Missing
                }
            }),
        );
    }
    let literal = match units {
        CodeUnits::Latin1(bytes) => regex.visit_literal_matches(bytes, step_limit, &mut visit),
        CodeUnits::Utf16(units) => regex.visit_literal_matches(units, step_limit, &mut visit),
    };
    if let Some((result, steps)) = literal {
        return (
            steps,
            result.map(|last| last.map_or(LastMatch::Missing, LastMatch::Literal)),
        );
    }
    let mut stream = MatchStream::new(regex, units, 0, false, step_limit, std::mem::take(scratch));
    let mut last = LastMatch::Missing;
    let result = loop {
        match stream.next() {
            None => break Ok(last),
            Some(Err(error)) => break Err(error),
            Some(Ok(slots)) => {
                visit(slots.range());
                last = LastMatch::Captured;
            }
        }
    };
    let (kept, steps) = stream.finish();
    *scratch = kept;
    (steps, result)
}

fn commit_legacy(
    interp: &mut crate::Interpreter,
    regexp: crate::regexp::JsRegExp,
    input: Value,
    last: LastMatch,
) {
    if !regexp.legacy_features_enabled(&interp.gc_heap) {
        return;
    }
    match last {
        LastMatch::Missing => {}
        LastMatch::Literal(range) => {
            crate::regexp_legacy::RegExpLegacyState::of_mut(&mut interp.gc_heap).record_match(
                input,
                range,
                std::iter::empty(),
            );
        }
        LastMatch::Captured => {
            let slots = interp.regex_scratch.get_mut().last_match();
            crate::regexp_legacy::RegExpLegacyState::of_mut(&mut interp.gc_heap)
                .record_slots(input, slots);
        }
    }
}

/// A plain template changes spans; a substitution template mixes runs of
/// the subject and several different ranges of the template.
enum ReplacementPlan {
    Plain(edits::Edits),
    Expanded(SmallVec<[SpliceRun; 16]>),
}

fn run(source: u8, range: std::ops::Range<usize>) -> SpliceRun {
    SpliceRun {
        source,
        start: range.start as u32,
        len: (range.end - range.start) as u32,
    }
}

fn invalid_length() -> NativeError {
    NativeError::RangeError {
        name: NAME,
        reason: "Invalid string length".to_string(),
    }
}

/// `@@replace` with a callable replacer: every match is found first, then
/// each callback runs with the subject re-read after it.
fn replace_functional(
    ctx: &mut NativeCtx<'_>,
    receiver: Value,
    input: Value,
    replacement: Value,
) -> Result<Value, NativeError> {
    ctx.scope(|mut scope| {
        let receiver = scope.value(receiver);
        let input = scope.value(input);
        let replacement = scope.value(replacement);
        let _ = scope
            .raw(input)
            .as_string(scope.context().heap())
            .expect("replace subject is a string")
            .flatten_in_place(scope.context().heap_mut());
        let regexp = scope.raw(receiver).as_regexp().expect("pristine RegExp");
        let subject = scope
            .raw(input)
            .as_string(scope.context().heap())
            .expect("replace subject is a string");
        let flags = regexp.flags(scope.context().heap());
        let context = scope.context();
        let search = context.regex_search();
        let heap = context.heap();
        if flags.global {
            regexp.set_last_index(heap, 0);
        }
        let execution = subject.with_code_units(heap, |units| {
            regexp.find_batch(
                heap,
                units,
                0,
                if flags.global { usize::MAX } else { 1 },
                &search,
            )
        });
        let matches = crate::regexp::finish_execution(scope.context(), execution)?;
        if matches.is_empty() {
            return Ok(scope.finish(input));
        }
        if let Some(last) = matches.last() {
            let subject = scope.raw(input);
            scope.with_turn_parts(|interp, _| {
                crate::regexp_legacy::RegExpLegacyState::of_mut(&mut interp.gc_heap).record_match(
                    subject,
                    last.range.clone(),
                    last.captures.iter(),
                );
            });
        }
        let named = matches
            .first()
            .is_some_and(|m| m.named_groups().next().is_some());
        let out = build_functional(&mut scope, replacement, input, &matches, named)?;
        let result = out.finish(scope.context().heap_mut())?;
        let result = scope.value(Value::string(result));
        Ok(scope.finish(result))
    })
}

/// Re-read each rooted subject span after callbacks may have moved its cell.
fn build_functional(
    scope: &mut NativeScope<'_, '_>,
    replacement: Local<'_>,
    input: Local<'_>,
    matches: &crate::regexp::engine::MatchBatch,
    named: bool,
) -> Result<UnitSink, NativeError> {
    let size = scope
        .raw(input)
        .as_string(scope.context().heap())
        .expect("replace subject is a string")
        .len() as usize;
    let mut out = UnitSink::with_capacity(size);
    let mut next = 0;
    for matched in matches.iter() {
        let position = matched.range.start;
        if position >= next {
            extend_subject(scope, input, next..position, &mut out);
        }
        let start = out.len();
        let result = call_replacer(scope, replacement, input, &matched, named)?;
        let result = scope.raw(result);
        let result =
            crate::regexp_prototype::coerce_to_jsstring_runtime(scope.context(), &result, NAME)?;
        result.with_code_units(scope.context().heap(), |units| out.extend(units));
        if position >= next {
            next = matched.range.end;
        } else {
            out.truncate(start);
        }
        if out.len() > MAX_STRING_UNITS {
            return Err(invalid_length());
        }
    }
    extend_subject(scope, input, next.min(size)..size, &mut out);
    if out.len() > MAX_STRING_UNITS {
        return Err(invalid_length());
    }
    Ok(out)
}

fn extend_subject(
    scope: &mut NativeScope<'_, '_>,
    input: Local<'_>,
    range: std::ops::Range<usize>,
    out: &mut UnitSink,
) {
    let input = scope.raw(input);
    let heap = scope.context().heap();
    input
        .as_string(heap)
        .expect("replace subject is a string")
        .with_code_units(heap, |units| out.extend(units.slice(range)));
}

/// A callback-built result assembled one byte per unit until a unit past
/// Latin-1 arrives, then widened once.
enum UnitSink {
    Latin1(Vec<u8>),
    Utf16(Vec<u16>),
}

impl UnitSink {
    fn with_capacity(capacity: usize) -> Self {
        Self::Latin1(Vec::with_capacity(capacity))
    }

    fn len(&self) -> usize {
        match self {
            Self::Latin1(bytes) => bytes.len(),
            Self::Utf16(units) => units.len(),
        }
    }

    fn truncate(&mut self, len: usize) {
        match self {
            Self::Latin1(bytes) => bytes.truncate(len),
            Self::Utf16(units) => units.truncate(len),
        }
    }

    fn widen(&mut self) -> &mut Vec<u16> {
        if let Self::Latin1(bytes) = self {
            let mut units = Vec::with_capacity(bytes.capacity().max(bytes.len() * 2));
            units.extend(bytes.iter().map(|&byte| u16::from(byte)));
            *self = Self::Utf16(units);
        }
        match self {
            Self::Utf16(units) => units,
            Self::Latin1(_) => unreachable!("widened above"),
        }
    }

    fn extend(&mut self, units: CodeUnits<'_>) {
        match (&mut *self, units) {
            (Self::Latin1(bytes), CodeUnits::Latin1(more)) => bytes.extend_from_slice(more),
            (Self::Utf16(units), CodeUnits::Latin1(more)) => {
                units.extend(more.iter().map(|&byte| u16::from(byte)));
            }
            (Self::Latin1(bytes), CodeUnits::Utf16(more)) if more.iter().all(|&u| u <= 0xff) => {
                bytes.extend(more.iter().map(|&unit| unit as u8));
            }
            (_, CodeUnits::Utf16(more)) => self.widen().extend_from_slice(more),
        }
    }

    fn finish(
        self,
        heap: &mut otter_gc::GcHeap,
    ) -> Result<crate::string::JsString, otter_gc::OutOfMemory> {
        match self {
            Self::Latin1(bytes) => crate::string::JsString::from_latin1(&bytes, heap),
            Self::Utf16(units) => crate::string::JsString::from_utf16_units(&units, heap),
        }
    }
}

/// `Call(replaceValue, undefined, « matched, ...captures, position, S [,
/// groups] »)` with every argument rooted.
fn call_replacer<'scope>(
    scope: &mut NativeScope<'scope, '_>,
    replacer: Local<'_>,
    input: Local<'_>,
    matched: &crate::regexp::engine::Match<'_>,
    named: bool,
) -> Result<Local<'scope>, NativeError> {
    let mut args = Vec::with_capacity(matched.captures.len() + 4);
    args.push(slice(scope, input, matched.range.clone())?);
    for capture in matched.captures.iter() {
        let value = match capture {
            Some(range) => slice(scope, input, range.clone())?,
            None => scope.undefined(),
        };
        args.push(value);
    }
    args.push(scope.number(matched.range.start as f64));
    args.push(input);
    if named {
        let groups = scope.bare_object()?;
        for (name, range) in matched.named_groups() {
            let value = match range {
                Some(range) => slice(scope, input, range)?,
                None => scope.undefined(),
            };
            scope.set(groups, name, value)?;
        }
        args.push(groups);
    }
    let undefined = scope.undefined();
    scope.call(replacer, undefined, &args)
}
