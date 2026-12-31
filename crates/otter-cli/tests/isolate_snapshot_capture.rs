//! Public snapshot capture, restore and startup-image contracts.
//!
//! # Contents
//! - Deterministic atoms, fixed roots and global lexical names.
//! - Donor authority, restored globals, weak bodies and collecting pressure.
//! - Startup native inventory and bootstrap/restore timing.
//!
//! # Invariants
//! - Construction and restore helpers keep by-value Runtime temporaries out
//!   of test frames, leaving the default Rust stack and native guard intact.
//! - Donor lifetimes, full collection and exact observable results stay checked.
//! - Cage placement may differ; captured structural identity must not.

use otter_modules::OtterModulesBuilderExt;
use otter_node::NodeApiBuilderExt;
use otter_web::WebApiBuilderExt;

#[cfg(any(target_vendor = "apple", target_os = "linux"))]
#[path = "isolate_snapshot_capture/startup_image_process.rs"]
mod startup_image_process;

fn build_runtime(builder: otter_runtime::RuntimeBuilder) -> Box<otter_runtime::Runtime> {
    Box::new(builder.build().expect("runtime build"))
}

fn full_surface_runtime() -> Box<otter_runtime::Runtime> {
    build_runtime(full_surface_builder())
}

fn full_surface_builder() -> otter_runtime::RuntimeBuilder {
    otter_runtime::Runtime::builder()
        .with_node_apis()
        .with_otter_modules()
        .with_web_apis()
}

fn restore_runtime(snapshot: &otter_runtime::RuntimeSnapshot) -> Box<otter_runtime::Runtime> {
    Box::new(otter_runtime::Runtime::from_isolate_snapshot(snapshot).expect("runtime restore"))
}

#[test]
fn capture_is_structurally_deterministic() {
    let mut a = full_surface_runtime();
    let mut b = full_surface_runtime();
    let snap_a = a.capture_isolate_snapshot().expect("capture a");
    let snap_b = b.capture_isolate_snapshot().expect("capture b");
    let diagnostics_a = snap_a.diagnostics();
    let diagnostics_b = snap_b.diagnostics();

    assert!(
        !diagnostics_a.atom_names().is_empty(),
        "a built isolate interned property names"
    );
    assert_eq!(
        diagnostics_a.atom_names(),
        diagnostics_b.atom_names(),
        "atom table must be a function of the build, not of the run"
    );
    assert_eq!(
        diagnostics_a.fixed_root_count(),
        diagnostics_b.fixed_root_count(),
        "fixed root walk must have identical shape"
    );
    assert_eq!(
        diagnostics_a.global_lexical_names(),
        diagnostics_b.global_lexical_names(),
        "global lexical key set must match"
    );
    assert!(
        diagnostics_a.object_count() > 1000,
        "the image holds the bootstrap graph, saw {}",
        diagnostics_a.object_count()
    );
}

#[test]
fn restore_round_trips_in_process() {
    let snapshot = {
        let mut source = full_surface_runtime();
        source.capture_isolate_snapshot().expect("capture")
    };
    let mut restored = restore_runtime(&snapshot);

    let before = restored
        .eval(otter_runtime::SourceInput::from_javascript(
            "`${typeof Object},${typeof JSON},${typeof process.cwd},${typeof process.cwd()}`",
        ))
        .expect("restored globals and captured dynamic native");
    assert_eq!(
        before.completion_string(),
        "function,object,function,string"
    );

    // A full collection over the restored heap must find a consistent
    // graph: every reachable slot relocated, nothing double-owned.
    restored.force_gc().expect("full GC over restored heap");
    let after = restored
        .eval(otter_runtime::SourceInput::from_javascript(
            "`${typeof Object},${typeof JSON},${typeof process.cwd()}`",
        ))
        .expect("restored globals after full GC");
    assert_eq!(after.completion_string(), "function,object,string");
}

#[test]
fn restore_preserves_donor_authority_and_non_overridden_config() {
    let snapshot = {
        let mut donor = build_runtime(
            otter_runtime::Runtime::builder()
                .capabilities(otter_runtime::CapabilitySet::allow_all())
                .max_stack_depth(777)
                .process_global(false)
                .worker_global(false),
        );
        donor.capture_isolate_snapshot().expect("capture")
    };

    let restored = restore_runtime(&snapshot);
    assert!(restored.capabilities().is_allow_all());
    assert_eq!(restored.max_stack_depth(), 777);
}

#[test]
fn restored_runtime_evaluates_javascript() {
    let mut source = full_surface_runtime();
    let snapshot = source.capture_isolate_snapshot().expect("capture");
    let mut restored = restore_runtime(&snapshot);
    // Host events (a child's exit, a server's request) run their callbacks
    // against the realm's host-script context before any script of the
    // restored run has executed.
    assert!(
        restored.realm_execution_context().is_some(),
        "a restored isolate keeps its realm's host-script context"
    );

    let result = restored
        .eval(otter_runtime::SourceInput::from_javascript("1 + 1"))
        .expect("eval on restored runtime");
    assert_eq!(result.completion_string(), "2");

    let json = restored
        .eval(otter_runtime::SourceInput::from_javascript(
            "JSON.stringify({restored: [1, 2, 3], re: /a+/.test('caaat')})",
        ))
        .expect("JSON + RegExp on restored runtime");
    assert_eq!(
        json.completion_string(),
        r#"{"restored":[1,2,3],"re":true}"#
    );

    let steps: &[(&str, &str, &str)] = &[
        ("plain method", "({ tag() { return 'ok' } }).tag()", "ok"),
        ("map ctor", "new Map([[1,2]]).size.toString()", "1"),
        (
            "plain class",
            "class P { tag() { return 'ok' } } new P().tag()",
            "ok",
        ),
        (
            "extends proto wiring",
            "class E1 extends Map {}; (Object.getPrototypeOf(E1) === Map).toString()",
            "true",
        ),
        (
            "extends construct",
            "class E2 extends Map {}; (new E2() instanceof Map).toString()",
            "true",
        ),
        (
            "reflect construct",
            "Reflect.construct(Map, [], Map).size.toString()",
            "0",
        ),
        (
            "extends object with method",
            "class E3 extends Object { tag() { return 'ok' } } new E3().tag()",
            "ok",
        ),
        (
            "subclass instance canonical getter",
            "class Q8 extends Map {} new Q8().size.toString()",
            "0",
        ),
        ("eval hook", "eval('2 + 3').toString()", "5"),
        ("string match via @@match", "'abc'.match(/b/)[0]", "b"),
        (
            "regexp @@match presence",
            "(typeof RegExp.prototype[Symbol.match]).toString()",
            "function",
        ),
        (
            "dynamic Function",
            "new Function('return \"fn-ok\"')()",
            "fn-ok",
        ),
        (
            "resizable ArrayBuffer",
            "const ab = new ArrayBuffer(8, {maxByteLength: 16}); ab.resize(16); ab.byteLength.toString()",
            "16",
        ),
        (
            "length-tracking TypedArray",
            "const ab2 = new ArrayBuffer(8, {maxByteLength: 16}); const ta = new Uint8Array(ab2); ab2.resize(12); ta.length.toString()",
            "12",
        ),
        (
            "subclass instance method (Map)",
            "class Q extends Map { tag() { return 'ok' } } new Q().tag()",
            "ok",
        ),
        (
            "subclass instance method (Set)",
            "class QS extends Set { tag() { return 'ok' } } new QS().tag()",
            "ok",
        ),
        (
            "subclass canonical through override chain",
            "class QM extends Map {} const m = new QM(); m.set(1, 2); m.get(1).toString()",
            "2",
        ),
        (
            "bootstrap host objects get their payloads back",
            "const bytes = new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0]); \
             [WebAssembly.validate(bytes), new WebAssembly.Memory({initial: 1}).buffer.byteLength, \
              WebAssembly.JSTag instanceof WebAssembly.Tag].join()",
            "true,65536,true",
        ),
        (
            "performance measures from this run",
            "(performance.now() < 60000 && Math.abs(performance.timeOrigin - Date.now()) < 60000).toString()",
            "true",
        ),
        (
            "registered symbols stay registered",
            "Symbol.keyFor(Object.getOwnPropertySymbols(new EventTarget())[0])",
            "otter.EventTarget.events",
        ),
    ];
    for (name, source, expected) in steps {
        let got = restored
            .eval(otter_runtime::SourceInput::from_javascript(*source))
            .unwrap_or_else(|err| panic!("{name} failed: {err}"));
        assert_eq!(got.completion_string(), *expected, "{name}");
    }
}

#[test]
fn a_full_collection_on_a_restored_isolate_loses_nothing() {
    let mut source = full_surface_runtime();
    let snapshot = source.capture_isolate_snapshot().expect("capture");
    source.force_gc().expect("donor full GC");
    let donor = source.heap_census();
    let donor_rows: Vec<(u8, u64)> = donor
        .old
        .rows
        .iter()
        .map(|row| (row.type_tag, row.object_count))
        .collect();

    let mut restored = restore_runtime(&snapshot);
    restored.force_gc().expect("restored full GC");
    let after = restored.heap_census();
    let after_by_tag: std::collections::HashMap<u8, u64> = after
        .old
        .rows
        .iter()
        .map(|row| (row.type_tag, row.object_count))
        .collect();
    // The restored isolate rebuilds its lookup caches empty, so bodies
    // the donor held ONLY through a cache legitimately die on the
    // first collection. What must never happen is a whole type
    // vanishing or a large bite out of one — that is the signature of
    // slots the relocation walk failed to rewrite (tagged compressed
    // words surfaced through stack temporaries, unvisited symbol
    // keys), which this test regresses.
    for (tag, donor_count) in &donor_rows {
        let after_count = after_by_tag.get(tag).copied().unwrap_or(0);
        assert!(
            after_count > 0,
            "type {tag:#x} vanished entirely after a restored-isolate GC ({donor_count} at donor)"
        );
        assert!(
            after_count * 2 >= *donor_count,
            "type {tag:#x} lost most of its bodies: donor {donor_count}, restored {after_count}"
        );
    }
}

#[test]
fn in_process_restored_isolate_survives_allocation_pressure() {
    let snapshot = {
        let mut source = full_surface_runtime();
        source.capture_isolate_snapshot().expect("capture")
    };
    let mut restored = restore_runtime(&snapshot);
    assert!(restored.restored_from_snapshot());

    let probe = restored
        .eval(otter_runtime::SourceInput::from_javascript(
            "var junk; for (var i = 0; i < 400000; i++) { junk = {a: i, b: [i, i + 1]}; }             JSON.stringify(['abc'.match(/b/)[0], new Map([[1, 2]]).get(1),              typeof RegExp.prototype[Symbol.match], new Set([3]).has(3)])",
        ))
        .expect("pressure loop on restored runtime");
    assert_eq!(probe.completion_string(), r#"["b",2,"function",true]"#);

    restored.force_gc().expect("full GC");
    let again = restored
        .eval(otter_runtime::SourceInput::from_javascript(
            "JSON.stringify(['xyz'.match(/y/)[0], [1, 2, 3].map(function(v) { return v * 2; })])",
        ))
        .expect("post-GC eval");
    assert_eq!(again.completion_string(), r#"["y",[2,4,6]]"#);
}

#[test]
fn bootstrap_weak_bodies_keep_working_after_restore() {
    // Seed weak bodies inside the bootstrap, the way an extension's install
    // script would: the donor captures under tenure-all, so registry cells
    // and weak tables land in old space and ride the image. A restore severs
    // the registry's cells, relocates the weak tables' entries and puts every
    // weak body back in the collector's weak registries.
    let snapshot = {
        let mut source = build_runtime(otter_runtime::Runtime::builder()
            .with_node_apis()
            .with_otter_modules()
            .with_web_apis()
            .extension_installer(otter_runtime::RuntimeExtensionInstaller::new(|ctx| {
                ctx.install_script(otter_runtime::SourceInput::from_javascript(
                    "globalThis.__fr = new FinalizationRegistry(function(){}); \
                     globalThis.__wr = new WeakRef(globalThis); \
                     for (var i = 0; i < 64; i++) { __fr.register({t: i}, i, {u: i}); } \
                     globalThis.__wm = new WeakMap(); globalThis.__wmKeys = []; \
                     for (var i = 0; i < 16; i++) { var k = {k: i}; __wmKeys.push(k); __wm.set(k, {v: i}); } \
                     globalThis.__wmEmpty = new WeakMap();",
                ))
            })));
        source.capture_isolate_snapshot().expect("capture")
    };

    let mut restored = restore_runtime(&snapshot);
    restored.force_gc().expect("full GC over severed registry");
    let probe = restored
        .eval(otter_runtime::SourceInput::from_javascript(
            "var fresh = []; \
             for (var i = 0; i < 2000; i++) { var k = {i: i}; fresh.push(k); __wmEmpty.set(k, {v: i}); } \
             var junk; for (var r = 0; r < 20; r++) { for (var i = 0; i < 100000; i++) { junk = {a: i}; } } \
             JSON.stringify([typeof __fr, __wr.deref() === undefined || __wr.deref() === globalThis, \
               __wmKeys.every(function (k, i) { return __wm.get(k).v === i; }), \
               fresh.every(function (k, i) { var e = __wmEmpty.get(k); return e !== undefined && e.v === i; })])",
        ))
        .expect("eval after severed-registry GC");
    assert_eq!(probe.completion_string(), r#"["object",true,true,true]"#);
}

#[test]
fn restore_is_cheaper_than_bootstrap() {
    use std::time::Instant;
    // Warm everything once, then capture the snapshot both paths share.
    let mut warm = full_surface_runtime();
    let snapshot = warm.capture_isolate_snapshot().expect("capture");

    const ROUNDS: u32 = 5;
    let build_started = Instant::now();
    for _ in 0..ROUNDS {
        let runtime = full_surface_runtime();
        std::hint::black_box(&runtime);
    }
    let build = build_started.elapsed() / ROUNDS;

    let restore_started = Instant::now();
    for _ in 0..ROUNDS {
        let runtime = restore_runtime(&snapshot);
        std::hint::black_box(&runtime);
    }
    let restore = restore_started.elapsed() / ROUNDS;

    eprintln!("SNAPSHOT-TIMING: build={build:?} restore={restore:?} per round over {ROUNDS}");
    assert!(
        restore < build,
        "restoring ({restore:?}) must beat rebuilding ({build:?})"
    );
}

#[test]
fn a_startup_image_names_no_closure() {
    // Every native the bootstrap makes is a static entry: the image carries
    // no host closure a later process would have to re-create, and an
    // encode that met one would refuse.
    fn check(runtime: &mut otter_runtime::Runtime) {
        let bytes = runtime.encode_startup_image().expect("encode");
        assert!(!bytes.is_empty());
    }
    check(&mut full_surface_runtime());
    let mut bare = build_runtime(otter_runtime::Runtime::builder());
    check(&mut bare);
}
