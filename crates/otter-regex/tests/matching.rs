//! End-to-end pattern semantics at the public matcher boundary.
//!
//! # Contents
//! - ECMAScript captures, assertions, character classes and Unicode matching.
//! - Width parity, work limits and reusable scratch with borrowed match views.
//!
//! # Invariants
//! - Owned test observations never retain a view across the next attempt.
//!
//! # See also
//! - `src/exec/native/tests.rs` compares both execution tiers and exact work.

use otter_regex::{ExecConfig, Flags, Regex};

/// Compile `pattern` under `flag_str` and return the first match's overall
/// `(start, end)` plus a `Vec` of capture `(start, end)` (or `None`), searching
/// from offset 0.
fn first_match(
    pattern: &str,
    flag_str: &str,
    subject: &str,
) -> Option<(usize, usize, Vec<Option<(usize, usize)>>)> {
    let flags = Flags::from_str_lossy(flag_str);
    let re = Regex::compile_str(pattern, flags).expect("compile");
    let units: Vec<u16> = subject.encode_utf16().collect();
    let mut it = re.find_utf16(&units, 0, ExecConfig::default());
    match it.next() {
        Some(Ok(m)) => {
            let caps = m
                .captures
                .iter()
                .map(|c| c.as_ref().map(|r| (r.start, r.end)))
                .collect();
            Some((m.range.start, m.range.end, caps))
        }
        _ => None,
    }
}

fn matched_text(pattern: &str, flag_str: &str, subject: &str) -> Option<String> {
    let flags = Flags::from_str_lossy(flag_str);
    let re = Regex::compile_str(pattern, flags).expect("compile");
    let units: Vec<u16> = subject.encode_utf16().collect();
    let mut it = re.find_utf16(&units, 0, ExecConfig::default());
    match it.next() {
        Some(Ok(m)) => Some(String::from_utf16_lossy(&units[m.range.clone()])),
        _ => None,
    }
}

#[test]
fn literal_and_offset() {
    assert_eq!(
        first_match("bc", "", "abcd").map(|m| (m.0, m.1)),
        Some((1, 3))
    );
    assert_eq!(first_match("zz", "", "abcd"), None);
}

#[test]
fn dot_excludes_newline_unless_dotall() {
    assert_eq!(matched_text("a.b", "", "a\nb"), None);
    assert_eq!(matched_text("a.b", "s", "a\nb").as_deref(), Some("a\nb"));
}

#[test]
fn star_is_greedy_plus_lazy() {
    assert_eq!(matched_text("a+", "", "aaaa").as_deref(), Some("aaaa"));
    assert_eq!(matched_text("a+?", "", "aaaa").as_deref(), Some("a"));
    assert_eq!(matched_text("a*", "", "bbb").as_deref(), Some(""));
}

#[test]
fn counted_quantifier() {
    assert_eq!(matched_text("a{2,3}", "", "aaaa").as_deref(), Some("aaa"));
    assert_eq!(matched_text("a{2}", "", "aaaa").as_deref(), Some("aa"));
    assert_eq!(matched_text("a{2,}", "", "aaaa").as_deref(), Some("aaaa"));
}

#[test]
fn alternation_priority() {
    assert_eq!(matched_text("ab|abc", "", "abc").as_deref(), Some("ab"));
    assert_eq!(matched_text("abc|ab", "", "abc").as_deref(), Some("abc"));
}

#[test]
fn character_classes() {
    assert_eq!(matched_text("[a-c]+", "", "abcd").as_deref(), Some("abc"));
    assert_eq!(matched_text("[^a-c]+", "", "abcd").as_deref(), Some("d"));
    assert_eq!(matched_text("\\d+", "", "x123y").as_deref(), Some("123"));
    assert_eq!(matched_text("\\w+", "", " a_9 ").as_deref(), Some("a_9"));
    assert_eq!(
        matched_text("[\\d.]+", "", "v1.2.3!").as_deref(),
        Some("1.2.3")
    );
}

#[test]
fn anchors_and_boundaries() {
    assert_eq!(
        first_match("^abc", "", "abc").map(|m| (m.0, m.1)),
        Some((0, 3))
    );
    assert_eq!(first_match("^abc", "", "xabc"), None);
    assert_eq!(
        first_match("c$", "", "abc").map(|m| (m.0, m.1)),
        Some((2, 3))
    );
    assert_eq!(
        matched_text("\\bword\\b", "", "a word here").as_deref(),
        Some("word")
    );
    assert_eq!(first_match("\\bword\\b", "", "swordfish"), None);
}

#[test]
fn multiline_anchors() {
    assert_eq!(
        first_match("^b", "m", "a\nb\nc").map(|m| (m.0, m.1)),
        Some((2, 3))
    );
    assert_eq!(first_match("^b", "", "a\nb\nc"), None);
}

#[test]
fn assertions_commit_atomically_and_restore_the_enclosing_region() {
    assert_eq!(first_match(r"^(?=(a|ab))\1c$", "", "abc"), None);
    assert_eq!(
        first_match(r"^(?:(?=(a+))\1d|a+)b$", "", "aaab"),
        Some((0, 4, vec![None]))
    );
    assert_eq!(
        first_match(r"(?<=([ab])(?=(c)))c", "", "abc"),
        Some((2, 3, vec![Some((1, 2)), Some((2, 3))]))
    );
    // A successful inner lookahead makes its negative parent fail. An
    // enclosing negative assertion succeeds without publishing any writes.
    assert_eq!(
        first_match(r"^(?!(a)(?!(?=(b))))ab$", "", "ab"),
        Some((0, 2, vec![None, None]))
    );
}

#[test]
fn repeated_scans_respect_boundaries_and_recheck_the_first_continuation() {
    let left = "a".repeat(80);
    let right = "a".repeat(50);
    let text = format!("{left}!{right}b");
    for pattern in [r"(?=a)(a+)b", r"(?=a)(a+?)b", r"(?=a)([^!]+?)b"] {
        assert_eq!(
            first_match(pattern, "", &text),
            Some((81, 132, vec![Some((81, 131))]))
        );
    }
    // A run's extent is independent of captures. Its continuation is not.
    assert_eq!(
        first_match(r"(?=a)(a+)\1b", "", &format!("a{left}b")),
        Some((1, 82, vec![Some((1, 41))]))
    );
    // The same PC can be reached in decreasing position order in a lookbehind.
    assert_eq!(
        first_match(r"(?<=b(a+?)a*)!", "", &format!("b{left}!")),
        Some((81, 82, vec![Some((1, 2))]))
    );
}

#[test]
fn quantified_assertion_keeps_only_its_final_capture() {
    let subject = "a".repeat(128);
    assert_eq!(
        first_match(r"^(?=(a)+)a+$", "", &subject),
        Some((0, 128, vec![Some((127, 128))]))
    );
    assert_eq!(
        first_match(r"^(?:(?=(a)+)b|a+)$", "", &subject),
        Some((0, 128, vec![None]))
    );
}

#[test]
fn nested_assertions_charge_entries_once_and_returns_are_free() {
    let re = Regex::compile_str(r"^(?=(?=a)(?!b))a$", Flags::default()).unwrap();
    let units = [b'a' as u16];
    let mut it = re.find_utf16(&units, 0, ExecConfig { step_limit: 3 });
    assert!(matches!(
        it.next(),
        Some(Err(otter_regex::ExecError::StepLimitExceeded))
    ));
    let mut it = re.find_utf16(&units, 0, ExecConfig { step_limit: 4 });
    assert!(matches!(it.next(), Some(Ok(_))));
}

#[test]
fn capturing_groups() {
    let m = first_match("(a)(b)(c)", "", "abc").unwrap();
    assert_eq!((m.0, m.1), (0, 3));
    assert_eq!(m.2, vec![Some((0, 1)), Some((1, 2)), Some((2, 3))]);
}

#[test]
fn optional_group_is_unset() {
    let m = first_match("(a)(b)?c", "", "ac").unwrap();
    assert_eq!(m.2, vec![Some((0, 1)), None]);
}

#[test]
fn backreference() {
    assert_eq!(matched_text("(ab)\\1", "", "abab").as_deref(), Some("abab"));
    assert_eq!(matched_text("(ab)\\1", "", "abcd"), None);
}

#[test]
fn named_group_and_backref() {
    let flags = Flags::default();
    let re = Regex::compile_str("(?<pair>ab)\\k<pair>", flags).unwrap();
    let units: Vec<u16> = "abab".encode_utf16().collect();
    let m_owned = re
        .find_utf16(&units, 0, ExecConfig::default())
        .collect_first()
        .unwrap()
        .unwrap();
    let m = m_owned.as_match();
    assert_eq!(m.named_group("pair"), Some(0..2));
}

#[test]
fn quantified_duplicate_named_group_clears_previous_iteration_capture() {
    let flags = Flags::default();
    let re = Regex::compile_str("(?:(?:(?<x>a)|(?<x>b)|c)\\k<x>){2}", flags).unwrap();
    let units: Vec<u16> = "aac".encode_utf16().collect();
    let m_owned = re
        .find_utf16(&units, 0, ExecConfig::default())
        .collect_first()
        .unwrap()
        .unwrap();
    let m = m_owned.as_match();
    assert_eq!(m.range, 0..3);
    assert_eq!(m.named_group("x"), None);
}

#[test]
fn duplicate_named_backreference_uses_participating_capture() {
    let flags = Flags::default();
    let re = Regex::compile_str("(?:(?<x>a)|(?<x>b))\\k<x>", flags).unwrap();

    let aa: Vec<u16> = "aa".encode_utf16().collect();
    let aa_match_owned = re
        .find_utf16(&aa, 0, ExecConfig::default())
        .collect_first()
        .unwrap()
        .unwrap();
    let aa_match = aa_match_owned.as_match();
    assert_eq!(
        aa_match.captures.iter().collect::<Vec<_>>(),
        vec![Some(0..1), None]
    );
    assert_eq!(aa_match.named_group("x"), Some(0..1));

    let bb: Vec<u16> = "bb".encode_utf16().collect();
    let bb_match_owned = re
        .find_utf16(&bb, 0, ExecConfig::default())
        .collect_first()
        .unwrap()
        .unwrap();
    let bb_match = bb_match_owned.as_match();
    assert_eq!(
        bb_match.captures.iter().collect::<Vec<_>>(),
        vec![None, Some(0..1)]
    );
    assert_eq!(bb_match.named_group("x"), Some(0..1));
}

#[test]
fn duplicate_named_backreference_is_empty_when_no_candidate_participates() {
    let flags = Flags::default();
    let re = Regex::compile_str("^(?:(?<a>x)|(?<a>y)|z)\\k<a>$", flags).unwrap();
    let units: Vec<u16> = "z".encode_utf16().collect();
    let m_owned = re
        .find_utf16(&units, 0, ExecConfig::default())
        .collect_first()
        .unwrap()
        .unwrap();
    let m = m_owned.as_match();
    assert_eq!(m.range, 0..1);
    assert_eq!(m.captures.iter().collect::<Vec<_>>(), vec![None, None]);
    assert_eq!(m.named_group("a"), None);
}

#[test]
fn case_insensitive_ascii() {
    assert_eq!(matched_text("abc", "i", "ABC").as_deref(), Some("ABC"));
    assert_eq!(
        matched_text("[a-z]+", "i", "HeLLo").as_deref(),
        Some("HeLLo")
    );
}

#[test]
fn lookahead() {
    // foo not followed by bar
    assert_eq!(
        matched_text("foo(?!bar)", "", "foobaz").as_deref(),
        Some("foo")
    );
    assert_eq!(first_match("foo(?!bar)", "", "foobar"), None);
    // positive lookahead
    assert_eq!(
        matched_text("foo(?=bar)", "", "foobar").as_deref(),
        Some("foo")
    );
}

#[test]
fn lookbehind() {
    // match digits preceded by '$'
    assert_eq!(
        matched_text("(?<=\\$)\\d+", "", "$42").as_deref(),
        Some("42")
    );
    assert_eq!(first_match("(?<=\\$)\\d+", "", "#42"), None);
    // negative lookbehind
    assert_eq!(
        matched_text("(?<!\\$)\\d+", "", "#42").as_deref(),
        Some("42")
    );
    let lookbehind_capture = first_match("(?<=(\\w){3})f", "", "abcdef").unwrap();
    assert_eq!((lookbehind_capture.0, lookbehind_capture.1), (5, 6));
    assert_eq!(lookbehind_capture.2[0], Some((2, 3)));
}

#[test]
fn unicode_surrogate_pair() {
    // U+1F600 is a surrogate pair in UTF-16; in u-mode `.` consumes both units.
    assert_eq!(
        matched_text(".", "u", "😀").map(|s| s.chars().count()),
        Some(1)
    );
    let m = first_match(".", "u", "😀").unwrap();
    assert_eq!((m.0, m.1), (0, 2));
}

#[test]
fn unicode_codepoint_escape() {
    assert_eq!(
        matched_text("\\u{1F600}", "u", "😀x").map(|s| s.chars().count()),
        Some(1)
    );
}

#[test]
fn global_iteration_yields_all_matches() {
    let flags = Flags::default();
    let re = Regex::compile_str("\\d+", flags).unwrap();
    let units: Vec<u16> = "a1b22c333".encode_utf16().collect();
    let found: Vec<String> = re
        .find_utf16(&units, 0, ExecConfig::default())
        .collect_batch(usize::MAX)
        .unwrap()
        .iter()
        .map(|m| String::from_utf16_lossy(&units[m.range]))
        .collect();
    assert_eq!(found, vec!["1", "22", "333"]);
}

#[test]
fn empty_match_terminates() {
    // `a*` matches empty everywhere; iteration must terminate, not loop.
    let flags = Flags::default();
    let re = Regex::compile_str("a*", flags).unwrap();
    let units: Vec<u16> = "bb".encode_utf16().collect();
    let count = re
        .find_utf16(&units, 0, ExecConfig::default())
        .collect_batch(usize::MAX)
        .unwrap()
        .len();
    assert_eq!(count, 3); // positions 0, 1, 2
}

#[test]
fn property_escapes() {
    // General_Category group, value, Script, and negation.
    assert_eq!(
        matched_text("\\p{L}+", "u", "abc123").as_deref(),
        Some("abc")
    );
    assert_eq!(matched_text("\\p{Lu}+", "u", "ABcd").as_deref(), Some("AB"));
    assert_eq!(
        matched_text("\\p{Script=Greek}+", "u", "αβγx").map(|s| s.chars().count()),
        Some(3)
    );
    assert_eq!(
        matched_text("[\\p{L}\\d]+", "u", "ab12!").as_deref(),
        Some("ab12")
    );
    assert_eq!(matched_text("\\P{L}", "u", "5").as_deref(), Some("5"));
    // Binary property.
    assert!(matched_text("\\p{White_Space}", "u", "a b").is_some());
}

#[test]
fn unicode_simple_case_folding() {
    // U+212A KELVIN SIGN folds to 'k' under Simple Case Folding (i + u).
    assert!(matched_text("\\u{212a}", "iu", "k").is_some());
    assert!(matched_text("\\u{212a}", "iu", "K").is_some());
    // Non-unicode `i` must not map a non-ASCII code point onto an ASCII one.
    assert!(matched_text("\\u212a", "i", "k").is_none());
    assert!(matched_text("\\u212a", "i", "K").is_none());
    // Greek final/medial sigma fold together under i + u.
    assert!(matched_text("\\u03c3", "iu", "\u{03c2}").is_some());
}

#[test]
fn legacy_octal_escapes() {
    // \101 = octal 101 = 65 = 'A'.
    assert_eq!(matched_text("\\101", "", "ZAZ").as_deref(), Some("A"));
    // \8 is a NonOctalDecimalEscape: the literal digit.
    assert_eq!(matched_text("\\8", "", "x8y").as_deref(), Some("8"));
    // Octal inside a class.
    assert_eq!(matched_text("[\\101]", "", "ZAZ").as_deref(), Some("A"));
}

#[test]
fn sloppy_identity_escapes_of_letters() {
    // In non-unicode mode `\p`/`\P`/`\C` are identity escapes, not property
    // escapes or special forms.
    assert_eq!(matched_text("\\P", "", "P").as_deref(), Some("P"));
    assert_eq!(matched_text("O\\PQ", "", "OPQ").as_deref(), Some("OPQ"));
    assert_eq!(matched_text("\\C", "", "C").as_deref(), Some("C"));
}

#[test]
fn quantified_zero_width_assertion_terminates() {
    let s = "a bZ cZZ dZZZ eZZZZ";
    assert_eq!(matched_text(".(?=Z)*", "", s).as_deref(), Some("a"));
    assert_eq!(matched_text(".(?=Z)+", "", s).as_deref(), Some("b"));
    assert_eq!(matched_text(".(?=Z)?", "", s).as_deref(), Some("a"));
}

#[test]
fn empty_body_star_terminates() {
    // The empty-iteration guard (§22.2.2.5.1) keeps these from looping forever.
    assert_eq!(matched_text("(a*)*", "", "aaa").as_deref(), Some("aaa"));
    assert_eq!(matched_text("(a*)*", "", "").as_deref(), Some(""));
    assert_eq!(matched_text("(?:)*", "", "x").as_deref(), Some(""));
}

/// Auto-possessification (§4 of `REGEX_RESEARCH.md`): a greedy repeat whose
/// give-back is provably futile (disjoint required follower) must keep identical
/// match semantics, and an *overlapping* follower must NOT be possessified
/// (give-back is then genuinely needed).
#[test]
fn possessive_disjoint_preserves_matches() {
    // `[a-z.]+` is disjoint from the required `@`: possessifiable. Leftmost scan
    // must still find the email after skipping the futile leading runs.
    assert_eq!(
        matched_text("([a-z.]+)@([a-z.]+)", "i", "aaa bbb@ccc end").as_deref(),
        Some("bbb@ccc")
    );
    // Captures are unchanged by possessification.
    assert_eq!(
        first_match("([a-z.]+)@([a-z.]+)", "i", "a.b@example.com"),
        Some((0, 15, vec![Some((0, 3)), Some((4, 15))]))
    );
    // A run with no following `@` yields no match (the whole-run skip must not
    // wrongly report one).
    assert_eq!(matched_text("[a-z]+@", "", "abc def ghi"), None);
}

#[test]
fn overlapping_follower_is_not_possessified() {
    // `\w+` overlaps the required `\d` (a digit is a word char), so give-back to
    // the final digit is the only way to satisfy `\d`. Possessifying here would
    // wrongly drop the match — it must still succeed.
    assert_eq!(matched_text(r"\w+\d", "", "abc1").as_deref(), Some("abc1"));
    assert_eq!(matched_text(r"\w+\w", "", "ab").as_deref(), Some("ab"));
    // Disjoint variant of the same shape stays correct too.
    assert_eq!(
        matched_text(r"[a-z]+\d", "", "abc1").as_deref(),
        Some("abc1")
    );
    assert_eq!(matched_text(r"[a-z]+\d", "", "abcd"), None);
}

#[test]
fn possessive_lead_run_skip_is_leftmost() {
    // Several disjoint-follower runs precede the match; the per-run skip must
    // land on the leftmost real match, not overshoot it.
    assert_eq!(
        first_match("[a-z]+@[a-z]+", "", "one two three@four five").map(|m| (m.0, m.1)),
        Some((8, 18))
    );
}

#[test]
fn step_budget_aborts_catastrophic_backtracking() {
    // Classic ReDoS pattern; a tight budget must surface an error, not hang.
    let flags = Flags::default();
    let re = Regex::compile_str("(a+)+$", flags).unwrap();
    let units: Vec<u16> = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa!".encode_utf16().collect();
    let cfg = ExecConfig {
        step_limit: 100_000,
    };
    let mut search = re.find_utf16(&units, 0, cfg);
    let result = search.next();
    assert!(matches!(result, Some(Err(_))));
}

#[test]
fn default_execution_decides_exponential_searches() {
    // Without a host budget the search runs to its answer: no match, never
    // an early "no match" from an internal ceiling.
    let regex = Regex::compile_str("(a|aa)+b", Flags::default()).expect("pattern");
    let subject = "a".repeat(24).encode_utf16().collect::<Vec<_>>();
    assert!(
        regex
            .find_utf16(&subject, 0, ExecConfig::default())
            .next()
            .is_none()
    );
}

/// §22.2.2.4 — a lookbehind body matches with direction -1: its alternatives
/// are tried left to right against text ending at the assertion point, so the
/// shortest listed alternative wins rather than the leftmost start offset.
#[test]
fn lookbehind_alternatives_match_right_to_left() {
    assert_eq!(
        first_match(r".*(?<=(..|...|....))(.*)", "", "xabcd")
            .expect("match")
            .2,
        vec![Some((3, 5)), Some((5, 5))]
    );
    assert_eq!(
        first_match(r".*(?<=(xx|xxx))(.*)", "", "xxabcd")
            .expect("match")
            .2,
        vec![Some((0, 2)), Some((2, 6))]
    );
}

/// A quantifier inside a lookbehind gives back towards the assertion point, and
/// a backreference to a group captured in the same body resolves against text
/// ending where the body currently is.
#[test]
fn lookbehind_backreference_and_quantifier_run_backwards() {
    assert_eq!(
        first_match(r"(?<=\1(\w+))c", "", "ababc").expect("match").2,
        vec![Some((2, 4))]
    );
    assert_eq!(
        first_match(r"(?<=\1(\w+))c", "", "ababbc")
            .expect("match")
            .2,
        vec![Some((4, 5))]
    );
    assert!(first_match(r"(?<=\1(\w+))c", "", "ababdc").is_none());
}

/// §22.2.2.5.1 RepeatMatcher step 2.b — an optional iteration that consumed
/// nothing fails, so the captures it wrote are rolled back. A mandatory
/// iteration has no such guard and keeps them.
#[test]
fn zero_length_optional_iteration_discards_its_captures() {
    assert_eq!(
        first_match(r"(?:(?=(abc)))a", "", "abc").expect("match").2,
        vec![Some((0, 3))]
    );
    assert_eq!(
        first_match(r"(?:(?=(abc))){1,1}a", "", "abc")
            .expect("match")
            .2,
        vec![Some((0, 3))]
    );
    assert_eq!(
        first_match(r"(?:(?=(abc)))?a", "", "abc").expect("match").2,
        vec![None]
    );
    assert_eq!(
        first_match(r"(?:(?=(abc))){0,1}a", "", "abc")
            .expect("match")
            .2,
        vec![None]
    );
}

/// §22.2.1 places no ceiling on a counted quantifier's DecimalDigits. A minimum
/// no subject could supply compiles and never matches; a maximum that large is
/// simply unbounded.
#[test]
fn counted_quantifier_accepts_bounds_beyond_the_engine_width() {
    let huge = "9007199254740991";
    assert!(first_match(&format!("b{{{huge}}}"), "u", "").is_none());
    assert!(first_match(&format!("b{{{huge},}}?"), "", "a").is_none());
    assert!(first_match(&format!("b{{{huge},{huge}}}"), "", "b").is_none());
    assert_eq!(
        matched_text(&format!("b{{1,{huge}}}"), "", "bbb"),
        Some("bbb".to_string())
    );
    // An inverted pair is still a syntax error at any width.
    assert!(Regex::compile_str(&format!("b{{{huge},5}}"), Flags::default()).is_err());
}

/// §22.2.2.10 — `\P{...}` is the complement CharSet, not a complemented
/// membership test, so under `i` the matcher folds its own members.
#[test]
fn negated_property_escape_folds_the_complement() {
    assert!(matched_text(r"(?i:\P{Lu})", "u", "A").is_some());
    assert!(matched_text(r"(?i:\P{Lu})", "u", "a").is_some());
    // A negated class still folds the listed members, so it rejects `A`.
    assert!(matched_text(r"(?i:[^\p{Lu}])", "u", "A").is_none());
}

/// Annex B §B.1.2 — inside a class, ClassControlLetter also admits the decimal
/// digits and `_`, so `[\c0]` is U+0010 rather than a literal backslash run.
#[test]
fn annex_b_class_control_letter_admits_digits_and_underscore() {
    assert_eq!(
        matched_text(r"[\c0]", "", "\u{0f}\u{10}\u{11}"),
        Some("\u{10}".to_string())
    );
    assert_eq!(
        matched_text(r"[\c_]", "", "\u{1e}\u{1f}\u{20}"),
        Some("\u{1f}".to_string())
    );
    // Outside a class the extension does not apply.
    assert!(matched_text(r"\c0", "", "\u{0f}\u{10}\u{11}").is_none());
}

/// All matches of `pattern` in `subject`, as `(start, end)` pairs.
fn all_matches(pattern: &str, flag_str: &str, subject: &str) -> Vec<(usize, usize)> {
    let flags = Flags::from_str_lossy(flag_str);
    let re = Regex::compile_str(pattern, flags).expect("compile");
    let units: Vec<u16> = subject.encode_utf16().collect();
    re.find_utf16(&units, 0, ExecConfig::default())
        .collect_batch(usize::MAX)
        .unwrap()
        .iter()
        .map(|m| (m.range.start, m.range.end))
        .collect()
}

/// A non-multiline `^` pins every match to offset 0, and a resumed search past
/// that offset finds nothing — including when every alternative is anchored.
#[test]
fn start_anchored_matches_only_at_offset_zero() {
    assert_eq!(all_matches("^ab", "", "abab"), vec![(0, 2)]);
    assert_eq!(all_matches("^foo|^bar", "", "bazfoobar"), Vec::new());
    assert_eq!(all_matches("^foo|^bar", "", "barfoo"), vec![(0, 3)]);
    // A capture group and a word boundary before the anchor keep it anchored.
    assert_eq!(all_matches("(^a)", "", "ba"), Vec::new());
    assert_eq!(all_matches("\\B^a", "", "ba"), Vec::new());
    // One unanchored alternative is enough to keep the whole pattern scanning.
    assert_eq!(all_matches("^foo|bar", "", "bazbar"), vec![(3, 6)]);
    // Under `m` the anchor holds after every line terminator.
    assert_eq!(all_matches("^ab", "m", "xx\nabab"), vec![(3, 5)]);

    let flags = Flags::from_str_lossy("");
    let re = Regex::compile_str("^ab", flags).expect("compile");
    let units: Vec<u16> = "abab".encode_utf16().collect();
    assert!(
        re.find_utf16(&units, 2, ExecConfig::default())
            .next()
            .is_none(),
        "a search resumed past offset 0 cannot satisfy `^`"
    );
}

/// The literal-prefix scan must land on every occurrence, including overlapping
/// candidates and alternatives that share only part of a head.
#[test]
fn literal_prefix_scan_finds_every_match() {
    assert_eq!(all_matches("abab", "", "abababab"), vec![(0, 4), (4, 8)]);
    assert_eq!(all_matches("aaa", "", "aaaaa"), vec![(0, 3)]);
    assert_eq!(
        all_matches("quick|quiet", "", "quiet quick quilt"),
        vec![(0, 5), (6, 11)]
    );
    // Only the shared head is required, so a partial head still matches.
    assert_eq!(all_matches("abc|abd", "", "zzabd"), vec![(2, 5)]);
    // A case-insensitive literal is not a verbatim unit sequence.
    assert_eq!(all_matches("abc", "i", "xxABCxx"), vec![(2, 5)]);
    // The scan must not fire on a literal that only appears past the subject end.
    assert_eq!(all_matches("abcd", "", "abc"), Vec::new());
    // A non-BMP literal is two units and still scans correctly.
    assert_eq!(all_matches("\u{1F600}x", "u", "y\u{1F600}x"), vec![(1, 4)]);
}

/// A literal behind a bounded-width head admits only the starts within its
/// offset window of an occurrence, so every match those starts produce must
/// still be found, leftmost first.
#[test]
fn required_literal_window_finds_every_match() {
    let date = r#"(^|[^\\])"\\\/Date\((-?[0-9]+)\)\\\/""#;
    let quote = r#""\/Date(12)\/""#;
    let scan = Regex::compile_str(date, Flags::default())
        .expect("compile")
        .describe();
    assert!(scan.contains("at 0..=1"), "{scan}");
    // The `^` arm puts the literal at offset 0; the class arm at offset 1.
    assert_eq!(all_matches(date, "", quote), vec![(0, 14)]);
    let after_space = format!(" {quote}");
    assert_eq!(all_matches(date, "", &after_space), vec![(0, 15)]);
    // An escaped quote rejects the class arm, and `^` holds only at 0.
    let escaped = format!("x\\{quote}");
    assert_eq!(all_matches(date, "", &escaped), Vec::new());
    let both = format!("{quote}, {quote}");
    assert_eq!(all_matches(date, "", &both), vec![(0, 14), (15, 30)]);
    // A subject without the literal has no match at all.
    assert_eq!(all_matches(date, "", &"x".repeat(4096)), Vec::new());
    // The window spans optional and fixed-width atoms in front of the literal.
    assert_eq!(
        all_matches("a?b?xyz", "", "abxyz bxyz xyz"),
        vec![(0, 5), (6, 10), (11, 14)]
    );
    assert_eq!(
        all_matches("[0-9]{2}:xyz", "", "1:xyz 12:xyz"),
        vec![(6, 12)]
    );
    // A loop in front leaves the window unbounded, which must not lose a match.
    assert_eq!(all_matches("a+xyz", "", "aaaaxyz"), vec![(0, 7)]);
    // Under `u` a window that would land between the halves of a pair starts
    // at the pair's lead instead.
    assert_eq!(all_matches(".?ab", "u", "\u{1F600}xab"), vec![(2, 5)]);
    assert_eq!(all_matches(".?ab", "u", "\u{1F600}ab"), vec![(0, 4)]);
}

#[test]
fn full_class_repeats_lower_to_dotall() {
    for (pattern, flags) in [
        (r"[\s\S]*?", ""),
        ("[^]+", "i"),
        (r"[\w\W]{2,}", "u"),
        (r"[\d\D]+", "v"),
    ] {
        let re = Regex::compile_str(pattern, Flags::from_str_lossy(flags)).unwrap();
        let program = re.describe();
        assert!(program.contains("repeat any dotall"), "{program}");
    }
    // A BMP-only range misses astral characters. String alternatives in
    // Unicode sets retain priority over the single-code-point members.
    assert_eq!(first_match(r"[\u0000-\uFFFF]+", "u", "😀"), None);
    assert_eq!(
        matched_text(r"[\s\S\q{ab}]+?", "v", "abc").as_deref(),
        Some("ab")
    );
}

#[test]
fn full_class_repeats_keep_direction_and_capture_bounds() {
    assert_eq!(
        first_match(r"^([\s\S]*?)(?=#)", "", "a\n#c#"),
        Some((0, 2, vec![Some((0, 2))]))
    );
    assert_eq!(
        first_match("(?<=#([^]{2,}))x", "", "#a\n#bbx"),
        Some((6, 7, vec![Some((1, 6))]))
    );
    assert_eq!(
        first_match("(?<=#([^]{2,}?))x", "", "#a\n#bbx"),
        Some((6, 7, vec![Some((4, 6))]))
    );
    assert_eq!(first_match("(?<=([^]{2,}))x", "", "ax"), None);
    for flags in ["u", "v"] {
        assert_eq!(first_match(r"[\s\S]{2,}", flags, "😀"), None);
        assert_eq!(
            first_match(r"^([\s\S]+?)", flags, "😀\n"),
            Some((0, 2, vec![Some((0, 2))]))
        );
    }
}

#[test]
fn full_class_repeats_keep_step_budget() {
    // One initial attempt, two lazy advances and three assertions.
    let re = Regex::compile_str(r"^([\s\S]*?)(?=#)", Flags::default()).unwrap();
    let mut search = re.find_latin1(b"a\n#c#", 0, ExecConfig { step_limit: 6 });
    assert_eq!(search.next().unwrap().unwrap().range, 0..2);
    assert_eq!(search.steps_executed(), 6);
    let mut short = re.find_latin1(b"a\n#c#", 0, ExecConfig { step_limit: 5 });
    assert!(matches!(
        short.next(),
        Some(Err(otter_regex::ExecError::StepLimitExceeded))
    ));

    // A nonempty repeat cannot start at the end of the subject.
    let re = Regex::compile_str(r"[\s\S]+", Flags::default()).unwrap();
    let mut search = re.find_latin1(b"a", 0, ExecConfig { step_limit: 1 });
    assert_eq!(search.next().unwrap().unwrap().range, 0..1);
    assert!(search.next().is_none());
    assert_eq!(search.steps_executed(), 1);
}

/// A fused repeat under `u`/`v` counts *code points*: give-back must step whole
/// surrogate pairs, and `min` must be a repetition count, not a unit count.
#[test]
fn fused_repeat_is_code_point_wise_under_unicode() {
    assert_eq!(
        matched_text(".+", "u", "\u{1F600}\u{1F601}").as_deref(),
        Some("\u{1F600}\u{1F601}")
    );
    // Two astral repetitions satisfy `{2,}`; one does not.
    assert_eq!(
        matched_text(".{2,}", "u", "\u{1F600}\u{1F601}").as_deref(),
        Some("\u{1F600}\u{1F601}")
    );
    assert_eq!(matched_text(".{2,}", "u", "\u{1F600}"), None);
    // Give-back over astral repetitions: the trailing atom must reclaim exactly
    // one code point, not one code unit.
    assert_eq!(
        matched_text(
            "[\u{1F600}-\u{1F64F}]+\u{1F64F}",
            "u",
            "\u{1F600}\u{1F601}\u{1F64F}"
        )
        .as_deref(),
        Some("\u{1F600}\u{1F601}\u{1F64F}")
    );
    // Lazy repeats give forward by whole code points too.
    assert_eq!(
        matched_text(".+?\u{1F64F}", "u", "\u{1F600}\u{1F601}\u{1F64F}").as_deref(),
        Some("\u{1F600}\u{1F601}\u{1F64F}")
    );
    // Without `u` the same subject is matched per code unit.
    assert_eq!(
        matched_text(".{4}", "", "\u{1F600}\u{1F601}").as_deref(),
        Some("\u{1F600}\u{1F601}")
    );
    // A lookbehind runs the fused repeat backwards over code points.
    assert_eq!(
        matched_text("(?<=[\u{1F600}-\u{1F64F}]+)x", "u", "\u{1F600}\u{1F601}x").as_deref(),
        Some("x")
    );
}

/// An unmatchable alternative contributes no path, and an unmatchable element
/// makes its whole sequence unmatchable.
#[test]
fn unmatchable_alternatives_are_dropped() {
    assert_eq!(all_matches("[]|foo", "", "zzfoo"), vec![(2, 5)]);
    assert_eq!(all_matches("[]", "", "abc"), Vec::new());
    assert_eq!(all_matches("a[]b", "", "ab"), Vec::new());
    // `[^]` is the complement of the empty set and matches anything.
    assert_eq!(all_matches("[^]", "", "a"), vec![(0, 1)]);
    // A negative lookahead over an unmatchable body always succeeds.
    assert_eq!(all_matches("(?![])a", "", "a"), vec![(0, 1)]);
}

/// A one-byte subject is searched in place and must find exactly what the same
/// subject finds as UTF-16: every scan strategy, flag and atom family, plus
/// pattern units no one-byte subject can hold.
#[test]
fn latin1_subjects_match_like_their_utf16_form() {
    let patterns = [
        ("quick", ""),
        ("qu[a-z]+k", ""),
        ("QUICK", "i"),
        ("(^|[^\\\\])\"x\\(", ""),
        ("\\bfox\\b", ""),
        ("o\\w*", "g"),
        ("(\\w)\\1", ""),
        ("(?<=a)b", ""),
        ("(?<!a)b+", ""),
        ("^b", "m"),
        ("x$", "m"),
        ("caf\u{e9}", ""),
        ("CAF\u{c9}", "i"),
        ("\u{100}", ""),
        ("a\u{100}|ab", ""),
        ("[\u{e0}-\u{ff}]+", ""),
        ("[^ ]+", "u"),
        (".+?o", "s"),
        ("\\s*$", "g"),
        ("(a|b)*c", ""),
    ];
    let subjects = [
        "the quick brown fox jumps over the lazy dog",
        "aab bab abb\nbx\nx caf\u{e9} CAF\u{c9} \u{e0}\u{ff}",
        "\\\"x( \"x( z\"x(",
        "",
        "ab",
    ];
    for (pattern, flags) in patterns {
        let re = Regex::compile_str(pattern, Flags::from_str_lossy(flags)).expect("compile");
        for subject in subjects {
            let wide: Vec<u16> = subject.encode_utf16().collect();
            let narrow: Vec<u8> = wide
                .iter()
                .map(|&u| u8::try_from(u).expect("one-byte"))
                .collect();
            let collect = |found: otter_regex::MatchBatch| {
                found
                    .iter()
                    .map(|m| (m.range, m.captures.iter().collect::<Vec<_>>()))
                    .collect::<Vec<_>>()
            };
            let wide_found = collect(
                re.find_utf16(&wide, 0, ExecConfig::default())
                    .collect_batch(usize::MAX)
                    .unwrap(),
            );
            let narrow_found = collect(
                re.find_latin1(&narrow, 0, ExecConfig::default())
                    .collect_batch(usize::MAX)
                    .unwrap(),
            );
            assert_eq!(
                narrow_found, wide_found,
                "/{pattern}/{flags} on {subject:?}"
            );
        }
    }
}

/// Buffers handed back by one search serve the next one, across patterns and
/// subject widths, without changing a result; buffers a pathological search
/// grew past the retained bound come back empty and still work.
#[test]
fn scratch_carries_between_searches() {
    use otter_regex::MatchScratch;
    let captures = Regex::compile_str("(a+)(b)?(c|d)", Flags::default()).expect("compile");
    let anchored = Regex::compile_str("^x(y)", Flags::default()).expect("compile");
    let nested = Regex::compile_str("(a|aa)*b", Flags::default()).expect("compile");
    let mut scratch = MatchScratch::default();
    for round in 0..3 {
        let subject: Vec<u16> = format!("zzaaac{round}aad").encode_utf16().collect();
        let mut found = captures.find_utf16_with(&subject, 0, ExecConfig::default(), scratch);
        let first = found.next().expect("a match").expect("within budget");
        assert_eq!(first.range, 2..6);
        assert_eq!(
            first.captures.iter().collect::<Vec<_>>(),
            vec![Some(2..5), None, Some(5..6)]
        );
        scratch = found.into_scratch();

        let latin: Vec<u8> = b"xy".to_vec();
        let mut found = anchored.find_latin1_with(&latin, 0, ExecConfig::default(), scratch);
        assert_eq!(
            found.next().expect("a match").expect("within budget").range,
            0..2
        );
        scratch = found.into_scratch();

        let deep: Vec<u16> = format!("{}b", "a".repeat(5000)).encode_utf16().collect();
        let mut found = nested.find_utf16_with(&deep, 0, ExecConfig::default(), scratch);
        assert_eq!(
            found.next().expect("a match").expect("within budget").range,
            0..5001
        );
        scratch = found.into_scratch();
    }
}

/// A start-anchored pattern rejects a subject whose first code point cannot
/// begin a match before running the matcher, and still matches every subject
/// that can: case folding, alternation, an empty subject and a surrogate pair.
#[test]
fn anchored_patterns_check_the_first_code_point() {
    assert_eq!(first_match("^ba", "", "pyvpx"), None);
    assert_eq!(first_match("^ba", "", "bax"), Some((0, 2, vec![])));
    assert_eq!(first_match("^ba", "", ""), None);
    assert_eq!(first_match("^b", "i", "Bz"), Some((0, 1, vec![])));
    assert_eq!(first_match("^\u{17F}", "iu", "s"), Some((0, 1, vec![])));
    assert_eq!(first_match("^(?:b|c)", "", "cb"), Some((0, 1, vec![])));
    assert_eq!(first_match("^(?:b|c)", "", "ab"), None);
    assert_eq!(
        first_match("^\u{1F600}x", "u", "\u{1F600}x"),
        Some((0, 3, vec![]))
    );
    assert_eq!(first_match("^\u{1F600}x", "u", "\u{1F601}x"), None);
    // An empty-matching pattern keeps no prefilter and still matches nothing.
    assert_eq!(first_match("^a*", "", "bbb"), Some((0, 0, vec![])));
    // Multiline `^` is not start-anchored: later lines still match.
    assert_eq!(first_match("^ba", "m", "x\nba"), Some((2, 4, vec![])));
}

/// §22.2.1.1: a name may repeat only across alternatives of one
/// disjunction, at any depth.
#[test]
fn duplicate_names_are_allowed_only_in_different_alternatives() {
    for pattern in [
        "(?<a>x)|(?<a>y)",
        "(?:(?<a>x)|(?<a>y))z",
        "((?<a>x)|y)|(?<a>z)",
        "(?:(?<a>x)|(?<b>y))(?:(?<c>x)|(?<d>y))",
    ] {
        assert!(
            Regex::compile_str(pattern, Flags::default()).is_ok(),
            "{pattern}"
        );
    }
    for pattern in [
        "(?<a>x)(?<a>y)",
        "(?<a>x(?<a>y))",
        "(?:(?<a>x)|y)(?<a>z)",
        "(?:(?<a>x)|y)(?:(?<a>z)|w)",
    ] {
        assert!(
            Regex::compile_str(pattern, Flags::default()).is_err(),
            "{pattern}"
        );
    }
}

/// Alternations in a row are checked in linear time. Enumerating the paths
/// through them doubled with each, and a pattern of forty never compiled.
#[test]
fn many_alternations_in_a_row_compile_quickly() {
    let pattern = "(?:a|b)".repeat(40) + "(?<n>c)";
    let started = std::time::Instant::now();
    assert!(Regex::compile_str(&pattern, Flags::default()).is_ok());
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
}
