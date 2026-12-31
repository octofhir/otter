//! Exact live capture prefixes while native scratch crosses pattern widths.
//!
//! # Contents
//! - A wide native search handing its buffers to narrower and empty-group ones.
//! - Owned snapshots remaining independent of subsequent matcher writes.
//! - Kept lending captures surviving a terminal miss on either tier.
//! - Progress marks excluded from lending, single and batch capture results.
//! - Unfiltered and first-set native windows preserve captures and work.
//!
//! # Invariants
//! - The native tier's retained capacity never becomes a logical capture count.
//! - Results exclude progress marks even when matcher scratch retains them.
//!
//! # See also
//! - [`super`] owns lending searches and retained scratch.

#![cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]

use super::*;

#[test]
fn complete_native_window_preserves_first_match_and_budget() {
    let regex = Regex::compile_str("([ab]+)?(c)?", Flags::default()).unwrap();
    let program = regex.program();
    assert!(program.required_literal.is_none() && program.prefilter.is_none());
    assert!((0..256).any(|_| regex.native.code::<u8>(program).is_some()));
    let text = b"xabc";
    let mut scratch = MatchScratch::default();
    for (start, limit) in [(0, u64::MAX), (1, u64::MAX), (1, 2), (4, u64::MAX)] {
        let mut oracle = regex.find_on_tier(text, start, ExecConfig { step_limit: limit }, None);
        let result = oracle
            .advance()
            .map_or(Ok(false), |status| status.map(|()| true));
        let sum =
            (result == Ok(true)).then(|| MatchSlots(oracle.current_slots()).capture_length_i32());
        assert_eq!(
            regex.search_first(text, start, false, limit, &mut scratch),
            (result, oracle.steps_executed()),
        );
        if let Some(sum) = sum {
            assert_eq!(
                scratch.0.as_ref().unwrap().last,
                LastSlots::Native(program.capture_slot_count())
            );
            assert_eq!(scratch.last_match().capture_length_i32(), sum);
        }
    }
}

#[test]
fn first_set_window_preserves_captures_and_candidate_steps() {
    fn check<U: Unit>(regex: &Regex, text: &[U]) {
        let code = native::compile::<U>(regex.program()).expect("native first-set fixture");
        code.prepare();
        for start in 0..=text.len() + 1 {
            for budget in [0, 3, u64::MAX] {
                let mut oracle =
                    regex.find_on_tier(text, start, ExecConfig { step_limit: budget }, None);
                let expected = oracle
                    .next_slots()
                    .transpose()
                    .map(|first| first.map(|slots| [slots.group(0), slots.group(1)]));
                let mut scratch = MatchScratch::default();
                let (found, steps) = regex
                    .native_first_window(text, start, false, budget, &mut scratch, &code)
                    .expect("the first set fits in a single window");
                let got = found.map(|hit| {
                    hit.then(|| {
                        let slots = scratch.last_match();
                        [slots.group(0), slots.group(1)]
                    })
                });
                assert_eq!(got, expected, "start={start}");
                assert_eq!(steps, oracle.steps_executed());
            }
        }
    }
    let regex = Regex::compile_str("[ab]([0-9])", Flags::default()).unwrap();
    assert!(regex.program().required_literal.is_none());
    assert!(regex.program().prefilter.is_some());
    check(&regex, b"ax b ab7 a3");
    check(&regex, &"ax Āb ab7 a3".encode_utf16().collect::<Vec<_>>());
}

#[test]
fn terminal_miss_preserves_the_last_successful_capture_bank() {
    fn check<U: Unit>(regex: &Regex, text: &[U]) {
        let code = native::compile::<U>(regex.program()).expect("native capture fixture");
        for tier in [None, Some(&code)] {
            let mut search = regex.find_on_tier(text, 0, ExecConfig::default(), tier);
            let first = search.next_slots().unwrap().unwrap();
            assert_eq!(first.range(), 0..2);
            assert_eq!(first.group(1), Some(0..1));
            let second = search.next_slots().unwrap().unwrap();
            assert_eq!(second.range(), 2..4);
            assert_eq!(second.group(1), Some(2..3));
            assert!(search.next_slots().is_none());
            let mut scratch = search.into_scratch_kept();
            let last = scratch.last_match();
            assert_eq!(last.range(), 2..4);
            assert_eq!(last.group(1), Some(2..3));
            assert_eq!(
                regex.search_first(text, 4, false, u64::MAX, &mut scratch).0,
                Ok(false)
            );
            assert_eq!(scratch.last_match().groups(), 0);
        }
    }

    let regex = Regex::compile_str("([ab])[cd]", Flags::default()).unwrap();
    check(&regex, b"acbdba");
    check(&regex, &"acbdba".encode_utf16().collect::<Vec<_>>());
}

#[test]
fn retained_native_capture_capacity_never_leaks_into_a_narrower_pattern() {
    let mut scratch = MatchScratch::default();
    let mut retained = Vec::new();
    for (pattern, text, groups) in [
        ("(a)(b)(c)(d)(e)", &b"abcde"[..], 5),
        ("(?<x>a)", &b"a"[..], 1),
        ("b", &b"b"[..], 0),
        ("(c)(d)", &b"cd"[..], 2),
    ] {
        let regex = Regex::compile_str(pattern, Flags::default()).unwrap();
        let code = native::compile::<u8>(regex.program()).expect("native-eligible capture fixture");
        code.prepare();
        let mut search = regex.find_latin1_with(text, 0, ExecConfig::default(), scratch);
        search.execution = Execution::Native(&code);
        let batch = search.collect_batch(usize::MAX).unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch.first().unwrap().captures.len(), groups);
        retained.push(batch);
        scratch = search.into_scratch();
    }
    assert_eq!(retained[0].first().unwrap().group(5), Some(4..5));
    assert_eq!(retained[1].first().unwrap().named_group("x"), Some(0..1));
    assert_eq!(retained[2].first().unwrap().captures.len(), 0);
    assert_eq!(retained[3].first().unwrap().group(2), Some(1..2));
}

#[test]
fn loop_progress_slots_never_become_captures_in_any_result_storage() {
    fn check<U: Unit>(regex: &Regex, text: &[U]) {
        let groups = regex.group_count() as usize;
        assert!(regex.program().slot_count() > regex.program().capture_slot_count());
        let code = native::compile::<U>(regex.program()).expect("native loop progress fixture");
        for tier in [None, Some(&code)] {
            let mut search = regex.find_on_tier(text, 0, ExecConfig::default(), tier);
            let view = search.next().unwrap().unwrap();
            assert_eq!(view.captures.len(), groups);
            assert_eq!(view.group(groups + 1), None);

            let mut search = regex.find_on_tier(text, 0, ExecConfig::default(), tier);
            let record = search.collect_first().unwrap().unwrap();
            assert_eq!(record.captures().len(), groups);
            assert_eq!(record.as_match().group(groups + 1), None);

            let mut search = regex.find_on_tier(text, 0, ExecConfig::default(), tier);
            let batch = search.collect_batch(usize::MAX).unwrap();
            assert!(!batch.is_empty());
            for view in batch.iter() {
                assert_eq!(view.captures.len(), groups);
                assert_eq!(view.group(groups + 1), None);
            }
        }
    }
    for pattern in ["(a?)*", "(?<x>a*)*"] {
        let regex = Regex::compile_str(pattern, Flags::default()).unwrap();
        check(&regex, b"aa b");
        check(&regex, &"aa b".encode_utf16().collect::<Vec<_>>());
    }
}
