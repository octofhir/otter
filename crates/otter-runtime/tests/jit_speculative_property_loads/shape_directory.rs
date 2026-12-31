//! Normal-policy proof of shared property lookup and accessor fallback.
//!
//! # Contents
//! - Megamorphic own reads enter an installed Graph generation, then an
//!   accessor mutation completes each source get without replay.
//! - Polymorphic reads may cross unrelated writes but observe every write
//!   to their own name, including through an alias.
//!
//! # Invariants
//! - Artifact capture alone does not prove execution: isolated entry probes
//!   must retain the exact generation without interpreter/Template dispatch.
//! - Effectful cached loads stay distinct; every accessor read executes once.
//!
//! # See also
//! - `crate::compare_with_entry_probes` owns the common execution proof.
use super::*;

#[test]
fn shared_property_loads_enter_native_code_and_call_each_accessor_once() {
    const SETUP: &str = r#"
const directoryObjects = [];
for (let index = 0; index < 18; index++) {
  const record = {};
  for (let key = 0; key < index; key++) record['before' + key] = key;
  record.value = index + 1;
  for (let key = 0; key < 12; key++) record['after' + key] = key;
  directoryObjects.push(record);
}
function directoryRead(record) {
  for (let spin = 0; spin < 3; spin++) {}
  const first = record.value;
  return first + record.value;
}
const directoryArgs = [directoryObjects[0]];
for (let call = 0; call < 9000; call++) {
  directoryArgs[0] = directoryObjects[call % 18];
  Reflect.apply(directoryRead, undefined, directoryArgs);
}
"#;
    const MUTATE: &str = r#"
let directoryGets = 0;
Object.defineProperty(directoryObjects[0], 'value', {
  get() { directoryGets++; return 11; }, configurable: true
});
directoryArgs[0] = directoryObjects[0];
let directorySum = 0;
for (let call = 0; call < 5000; call++) directorySum += Reflect.apply(directoryRead, undefined, directoryArgs);
String(directorySum) + '|' + directoryGets;
"#;
    let compiled = compare_with_entry_probes(
        SETUP,
        MUTATE,
        "110000|10000",
        &[entry_probe(
            "directoryRead",
            "String(directoryRead(directoryObjects[7]));",
            "16",
        )],
        &[entry_probe(
            "directoryRead",
            "String(directoryRead(directoryObjects[7]));",
            "16",
        )],
    );
    let generation = compiled
        .entry_probes
        .iter()
        .find(|(name, _)| name == "directoryRead")
        .expect("native directory generation")
        .1;
    let ir = &compiled.optimized_ir[&("directoryRead".to_owned(), generation)];
    assert_eq!(
        ir.matches("LoadPropertyCached").count(),
        2,
        "cached loads can invoke getters and must not be commoned: {ir}"
    );
    assert_eq!(
        compiled.entry_probes.first(),
        compiled.entry_probes.last(),
        "accessor fallback must retain the generation proved before mutation"
    );
}

#[test]
fn a_single_computed_name_survives_receiver_overflow_but_not_a_key_change() {
    const SETUP: &str = r#"
const directoryName = "score";
const records = [];
for (let index = 0; index < 18; ++index) {
    const record = {};
    // Continue into the second page with named additions. A fresh
    // computed addition after sixteen keys can switch to a dictionary.
    for (let i = 0; i < index && i < 16; ++i) record["prefix" + i] = i;
    if (index === 17) record.extra = 1;
    record.score = index + 1;
    record.other = -index;
    records.push(record);
}
function readDirectory(o, key, n) {
    let sum = 0;
    for (let i = 0; i < n; i++) sum += o[key];
    return sum;
}
for (let call = 0; call < 1800; ++call) {
    const index = call % 18;
    if (readDirectory(records[index], directoryName, 8) !== 8 * (index + 1)) throw 1;
}
"#;
    // Each kind of miss must start in the original native generation.
    for (source, expected, reason) in [
        (
            r#"
const dictionary = {};
for (let i = 0; i < 32; ++i) dictionary["unique" + i] = i;
dictionary.score = 9;
String(readDirectory(dictionary, directoryName, 3));
"#,
            "27",
            ExitReason::OwnDataMiss,
        ),
        (
            r#"
let reads = 0;
Object.defineProperty(records[0], "score", {get() { ++reads; return 7; }});
[readDirectory(records[0], directoryName, 3), reads].join(",");
"#,
            "21,3",
            ExitReason::OwnDataMiss,
        ),
        (
            r#"
const otherName = "other";
if (records[3][otherName] !== -3) throw 2;
String(readDirectory(records[3], otherName, 2));
"#,
            "-6",
            ExitReason::IdentityGuard,
        ),
        (
            r#"
let conversions = 0;
const key = {[Symbol.toPrimitive]() { ++conversions; return "other"; }};
[readDirectory(records[3], key, 2), conversions].join(",");
"#,
            "-6,2",
            ExitReason::IdentityGuard,
        ),
        (
            r#"
let traps = 0;
const proxy = new Proxy(records[0], { get() { ++traps; return 11; } });
[readDirectory(proxy, directoryName, 2), traps].join(",");
"#,
            "22,2",
            ExitReason::OwnDataMiss,
        ),
    ] {
        let run = compare_with_entry_probes(
            SETUP,
            source,
            expected,
            &[
                entry_probe(
                    "readDirectory",
                    "String(readDirectory(records[0], directoryName, 5));",
                    "5",
                ),
                entry_probe(
                    "readDirectory",
                    "String(readDirectory(records[17], directoryName, 5));",
                    "90",
                ),
            ],
            &[],
        );
        assert_eq!(run.entry_probes[0], run.entry_probes[1]);
        let ir = &run.optimized_ir[&run.entry_probes[0]];
        let before_loop = ir.split(" loop preds=").next().unwrap();
        assert!(
            before_loop.contains("CheckKeyAtom") && before_loop.contains("LoadShapedProperty"),
            "{ir}"
        );
        assert!(
            !ir.contains("LoadKeyedCached") && !ir.contains("LoadPropertyCached"),
            "{ir}"
        );
        let exits = run.optimizing_exits("readDirectory");
        assert!(
            matches!(exits.as_slice(), [(_, actual)] if *actual == reason),
            "{exits:?}"
        );
    }
}

#[test]
fn polymorphic_reads_move_only_across_writes_to_other_names() {
    const SETUP: &str = r#"
const front = { score: 4, mark: 0 };
const back = { a: 1, b: 2, c: 3, d: 4, e: 5, score: 7 };
function independent(record, sink, n) {
    let sum = 0;
    for (let i = 0; i < n; ++i) {
        sum += record.score;
        sink.mark = i;
    }
    return sum;
}
function overlapping(record, sink, n) {
    let sum = 0;
    for (let i = 0; i < n; ++i) {
        sum += record.score;
        sink.score = i;
    }
    return sum;
}
for (let i = 0; i < 2400; ++i) {
    const record = i % 2 ? front : back;
    if (independent(record, front, 5) !== (i % 2 ? 20 : 35)) throw 1;
    if (overlapping(record, front, 5) !== (i % 2 ? 10 : 35)) throw 2;
}
"#;
    let run = compare_with_entry_probes(
        SETUP,
        r#"
let reads = 0;
Object.defineProperty(back, 'score', { get() { return ++reads; } });
[independent(back, front, 3), reads, front.mark].join(',');
"#,
        "6,3,2",
        &[
            entry_probe("independent", "String(independent(back, front, 5));", "35"),
            entry_probe("independent", "String(independent(front, front, 5));", "20"),
            entry_probe("overlapping", "String(overlapping(back, front, 5));", "35"),
            entry_probe("overlapping", "String(overlapping(front, front, 5));", "10"),
        ],
        &[],
    );
    let ([independent, overlapping], []) = run.entry_probes.as_chunks::<2>() else {
        panic!("expected two entry probes per function");
    };
    for (pair, lifted) in [(independent, true), (overlapping, false)] {
        assert_eq!(pair[0], pair[1]);
        let ir = &run.optimized_ir[&pair[0]];
        let (preheader, body) = ir.split_once(" loop preds=").expect("retained loop");
        assert!(body.contains("StoreOwnField"), "{ir}");
        assert_eq!(ir.matches("LoadNamedProperty").count(), 1, "{ir}");
        assert_eq!(preheader.contains("LoadNamedProperty"), lifted, "{ir}");
    }
    let exits = run.optimizing_exits("independent");
    assert!(
        matches!(exits.as_slice(), [(_, ExitReason::ShapeGuard)]),
        "{exits:?}"
    );
}

#[test]
fn growing_append_reloads_the_element_base_before_the_second_read() {
    let run = compare_with_entry_probes(
        r#"
const cells = [{n: 1}, {n: 2}, {n: 3}];
function attach(record, array, i) {
    for (let spin = 0; spin < 4; ++spin) {}
    const first = array[i];
    record.extra = first;
    return first.n + array[i + 1].n;
}
function recordFor(i) { return {a: i, b: i, c: i, d: i}; }
for (let i = 0; i < 3000; ++i) {
    if (attach(recordFor(i), cells, i & 1) !== (i & 1 ? 5 : 3)) throw 1;
}
"#,
        r#"
let calls = 0;
const effect = { set extra(obj) { ++calls; cells[1] = {n: obj.n + 7}; } };
[attach(effect, cells, 0), calls].join(',');
"#,
        "9,1",
        &[entry_probe(
            "attach",
            "String(attach(recordFor(0), cells, 1));",
            "5",
        )],
        &[],
    );
    let ir = &run.optimized_ir[&run.entry_probes[0]];
    let (before, after) = ir
        .split_once("StoreNamedProperty { plan: GrowingPrograms")
        .unwrap_or_else(|| panic!("missing collecting append: {ir}"));
    assert!(
        before.contains("LoadElementsBase") && after.contains("LoadElementsBase"),
        "{ir}"
    );
}
