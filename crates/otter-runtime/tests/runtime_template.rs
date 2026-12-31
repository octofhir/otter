//! Reusable default-realm templates across direct and managed isolates.
//!
//! # Contents
//! Heap independence, concurrent restore limits and per-isolate scheduling.
//!
//! # Invariants
//! A donor occupies no slot after capture. Each restore owns its mutations.

use otter_runtime::embedding::{
    OtterError, ResourceAccount, ResourceClass, ResourceError, ResourceLimits, Runtime,
    RuntimeTemplate, SourceInput, WorkBudget, WorkBudgetExceededAction, WorkSliceDecision,
};

fn init() -> SourceInput {
    SourceInput::from_javascript(
        r#"
        const seed = { values: [11], pattern: /otter/i };
        globalThis.step = (function () {
            let n = 40;
            return () => ++n;
        })();
        globalThis.alias = seed;
        "#,
    )
}

#[test]
fn restored_patterns_keep_match_state_private_after_template_drop() {
    let template = Runtime::builder()
        .build_template(SourceInput::from_javascript(
            "const re = /([a-z]+)([0-9]+)/gi; re.lastIndex = 2; function scan() { const m = re.exec('xxAB12-CD34'); return m[1] + ':' + re.lastIndex; }"
        ), "patterns.js").unwrap();
    let mut a = template.build().unwrap();
    let mut b = template.build().unwrap();
    drop(template);
    assert_eq!(
        a.call_global("scan", &[]).unwrap().completion_string(),
        "AB:6"
    );
    a.force_gc().unwrap();
    assert_eq!(
        a.call_global("scan", &[]).unwrap().completion_string(),
        "CD:11"
    );
    drop(a);
    b.force_gc().unwrap();
    assert_eq!(
        b.call_global("scan", &[]).unwrap().completion_string(),
        "AB:6"
    );
}

#[test]
fn clones_own_their_closures_and_globals_across_collection() {
    fn send_sync<T: Send + Sync + Clone + 'static>() {}
    send_sync::<RuntimeTemplate>();
    let template = Runtime::builder()
        .build_template(init(), "seed.js")
        .unwrap();
    let mut first = template.build().unwrap();
    let mut second = template.clone().build().unwrap();
    drop(template);
    assert!(first.restored_from_snapshot() && second.restored_from_snapshot());
    assert_eq!(first.scripts_compiled(), 0);
    first
        .eval(SourceInput::from_javascript(
            "step(); alias.values.push(12);",
        ))
        .unwrap();
    first.force_gc().unwrap();
    second.force_gc().unwrap();
    let inspect = || {
        SourceInput::from_javascript(
            "[step(), seed.values.length, seed === alias, seed.pattern.test('Otter')].join(',')",
        )
    };
    assert_eq!(
        first.eval(inspect()).unwrap().completion_string(),
        "42,2,true,true"
    );
    assert_eq!(
        second.eval(inspect()).unwrap().completion_string(),
        "41,1,true,true"
    );
}

#[tokio::test]
async fn concurrent_handles_share_only_the_ledger_and_host_policy() {
    let account = ResourceAccount::new(
        ResourceLimits::builder()
            .limit(ResourceClass::Isolates, 2)
            .build(),
    );
    let count = || account.snapshot().get(ResourceClass::Isolates).current();
    let template = Runtime::builder()
        .resource_account(account.clone())
        .work_budget(WorkBudget {
            max_work_units_per_turn: Some(512),
            max_total_work_units: Some(1_000_000),
            on_exceeded: WorkBudgetExceededAction::Yield,
            ..WorkBudget::default()
        })
        .build_template(init(), "seed.js")
        .unwrap();
    assert_eq!(count(), 0);
    let (a, b) = tokio::join!(template.build_handle_async(), template.build_handle_async());
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(count(), 2);
    assert!(matches!(
        template.build(),
        Err(OtterError::Resource {
            error: ResourceError::Exhausted {
                class: ResourceClass::Isolates,
                ..
            }
        })
    ));
    assert_eq!(a.budget_report().remaining_work_units(), Some(1_000_000));
    let mut yields = 0;
    let result = a
        .run_script_with_yields(
            SourceInput::from_javascript("for (let i=0; i<20000; ++i) step(); step()"),
            "a.js",
            |_| {
                yields += 1;
                async { WorkSliceDecision::Resume }
            },
        )
        .await
        .unwrap();
    assert!(yields > 0);
    assert_eq!(result.completion_string(), "20041");
    assert_eq!(b.budget_report().remaining_work_units(), Some(1_000_000));
    assert_eq!(
        b.eval(SourceInput::from_javascript("step()"))
            .await
            .unwrap()
            .completion_string(),
        "41"
    );
    a.shutdown_and_wait().await;
    b.shutdown_and_wait().await;
    assert_eq!(count(), 0);
    let c = template.build_handle().unwrap();
    assert_eq!(
        c.eval(SourceInput::from_javascript("step()"))
            .await
            .unwrap()
            .completion_string(),
        "41"
    );
    c.shutdown_and_wait().await;
    assert_eq!(count(), 0);
}

#[test]
fn failed_initialization_returns_the_isolate_lease() {
    let account = ResourceAccount::new(
        ResourceLimits::builder()
            .limit(ResourceClass::Isolates, 1)
            .build(),
    );
    let result = Runtime::builder()
        .resource_account(account.clone())
        .build_template(
            SourceInput::from_javascript("throw Error('init failed')"),
            "seed.js",
        );
    assert!(matches!(result, Err(OtterError::Runtime { .. })));
    assert_eq!(account.snapshot().get(ResourceClass::Isolates).current(), 0);
}

#[test]
fn initialization_does_not_repeat_host_effects() {
    use otter_runtime::embedding::{ConsoleLevel, ConsoleSink};
    use std::sync::{Arc, Mutex};

    #[derive(Debug, Default)]
    struct Log(Mutex<Vec<String>>);
    impl ConsoleSink for Log {
        fn write(&self, _: ConsoleLevel, fields: &[String]) {
            self.0.lock().unwrap().push(fields.join(" "));
        }
    }

    let log = Arc::new(Log::default());
    let template = Runtime::builder()
        .console_sink(log.clone())
        .build_template(
            SourceInput::from_javascript(
                "console.log('init'); let n = 0; queueMicrotask(() => n++);",
            ),
            "seed.js",
        )
        .unwrap();
    for _ in 0..2 {
        template
            .build()
            .unwrap()
            .eval(SourceInput::from_javascript("console.log(++n)"))
            .unwrap();
    }
    assert_eq!(*log.0.lock().unwrap(), ["init", "2", "2"]);
}

#[test]
fn an_explicit_exit_cannot_publish_a_partially_initialized_template() {
    let result = Runtime::builder()
        .process_global(true)
        .build_template(SourceInput::from_javascript("process.exit(0);"), "seed.js");
    assert!(matches!(
        result,
        Err(OtterError::Config {
            reason: otter_runtime::ConfigError::TemplateExited { code: 0 }
        })
    ));
}

#[test]
fn captured_pages_and_shape_edges_have_independent_shared_lifetimes() {
    let account = ResourceAccount::new(ResourceLimits::builder().build());
    let retained = || {
        account
            .snapshot()
            .get(ResourceClass::ExternalBytes)
            .current()
    };
    let template = Runtime::builder()
        .resource_account(account.clone())
        .build_template(init(), "seed.js")
        .unwrap();
    let bytes = template.heap_image_bytes();
    assert!(bytes > 0);
    assert_eq!(retained(), bytes);
    let clone = template.clone();
    assert_eq!(retained(), bytes);
    drop(template);
    assert_eq!(retained(), bytes);
    drop(clone);
    assert_eq!(retained(), 0);

    let template = Runtime::builder()
        .resource_account(account.clone())
        .build_template(init(), "seed.js")
        .unwrap();
    let image_bytes = template.heap_image_bytes();
    let first = template.build().unwrap();
    let second = template.build().unwrap();
    let before_drop = retained();
    drop(template);
    let released_pages = before_drop - retained();
    assert!(released_pages > 0 && released_pages < image_bytes);
    let edge_bytes = image_bytes - released_pages;
    assert_eq!(edge_bytes % 16, 0);
    drop(first);
    assert!(retained() >= edge_bytes);
    drop(second);
    assert_eq!(retained(), 0);

    let capped = ResourceAccount::new(
        ResourceLimits::builder()
            .limit(ResourceClass::ExternalBytes, bytes - 1)
            .build(),
    );
    assert!(matches!(
        Runtime::builder()
            .resource_account(capped.clone())
            .build_template(init(), "seed.js"),
        Err(OtterError::Resource {
            error: ResourceError::Exhausted {
                class: ResourceClass::ExternalBytes,
                ..
            }
        })
    ));
    for class in [ResourceClass::ExternalBytes, ResourceClass::Isolates] {
        assert_eq!(capped.snapshot().get(class).current(), 0);
    }
}

#[test]
fn large_backing_store_keeps_references_and_isolate_ownership() {
    let template = Runtime::builder()
        .build_template(
            SourceInput::from_javascript(
                "const marker = { n: 41 }; const table = new Array(40000).fill(marker);",
            ),
            "large.js",
        )
        .unwrap();
    let mut a = template.build().unwrap();
    let mut b = template.build().unwrap();
    drop(template);
    a.eval(SourceInput::from_javascript("table[39999] = { n: 42 };"))
        .unwrap();
    for (runtime, expected) in [(&mut a, "41,42,false"), (&mut b, "41,41,true")] {
        runtime.force_gc().unwrap();
        assert_eq!(
            runtime
                .eval(SourceInput::from_javascript(
                    "[table[0].n, table[39999].n, table[39999] === marker].join(',')"
                ))
                .unwrap()
                .completion_string(),
            expected
        );
    }
}

#[test]
fn template_restore_charges_only_in_flight_image_bytes() {
    let class = ResourceClass::SnapshotRestoreBytes;
    let limit = 16 << 20;
    let account = ResourceAccount::new(ResourceLimits::builder().limit(class, limit).build());
    let template = Runtime::builder()
        .resource_account(account.clone())
        .build_template(init(), "seed.js")
        .unwrap();
    let bytes = template.heap_image_bytes();
    assert!(bytes > 0 && bytes < limit);
    // Simulate a concurrent restore leaving one byte too little headroom.
    let other = account.reserve_exact(class, limit - bytes + 1).unwrap();
    assert!(matches!(
        template.clone().build(),
        Err(OtterError::Resource {
            error: ResourceError::Exhausted {
                class: ResourceClass::SnapshotRestoreBytes,
                requested, ..
            }
        }) if requested == bytes
    ));
    assert_eq!(account.snapshot().get(ResourceClass::Isolates).current(), 0);
    drop(other);
    let other = account.reserve_exact(class, limit - bytes).unwrap();
    let first = template.build().unwrap();
    let second = template.build().unwrap();
    assert_eq!(account.snapshot().get(class).peak(), limit);
    drop(other);
    assert_eq!(account.snapshot().get(class).current(), 0);
    assert_eq!(account.snapshot().get(class).rejections(), 1);
    drop((first, second));
}

#[test]
fn restore_admission_includes_large_cells_before_copying() {
    fn restore_bytes(rows: usize) -> u64 {
        let source = format!("const data = new Array({rows}).fill({{ n: 1 }});");
        let mut donor = Runtime::builder().build().unwrap();
        donor.eval(SourceInput::from_javascript(&source)).unwrap();
        donor.force_gc().unwrap();
        let image = donor.capture_isolate_snapshot().unwrap();
        let requested = match Runtime::from_isolate_snapshot_with(
            &image,
            otter_runtime::embedding::SnapshotRuntimeOptions {
                max_heap_bytes: 1,
                ..Default::default()
            },
        ) {
            Err(OtterError::OutOfMemory {
                requested_bytes,
                heap_limit_bytes: 1,
            }) => requested_bytes,
            _ => panic!("one-byte cap must reject the complete image"),
        };
        let usage = image.resource_account().snapshot();
        let restore = usage.get(ResourceClass::SnapshotRestoreBytes);
        assert!(restore.peak() > 0);
        assert_eq!(restore.current(), 0);
        requested
    }
    // Adding 40,000 references must increase the restore charge even
    // when their backing store lives outside ordinary old-space pages.
    assert!(restore_bytes(40_000) >= restore_bytes(0) + 40_000 * 4);
}

#[test]
fn concurrent_large_numeric_tables_detach_only_their_own_writes() {
    let template = Runtime::builder()
        .build_template(
            SourceInput::from_javascript("const data = new Array(262145).fill(17);"),
            "table.js",
        )
        .unwrap();
    std::thread::scope(|scope| {
        for value in [31, 42] {
            let template = &template;
            scope.spawn(move || {
                let mut runtime = template.build().unwrap();
                let script =
                    format!("data[0]={value}; data[131072]={value}; data[262144]={value};");
                runtime.eval(SourceInput::from_javascript(&script)).unwrap();
                runtime.force_gc().unwrap();
                assert_eq!(
                    runtime
                        .eval(SourceInput::from_javascript(
                            "[data[0], data[131072], data[262144], data[131073]].join(',')"
                        ))
                        .unwrap()
                        .completion_string(),
                    format!("{value},{value},{value},17")
                );
            });
        }
    });
    let mut fresh = template.build().unwrap();
    drop(template);
    fresh.force_gc().unwrap();
    assert_eq!(
        fresh
            .eval(SourceInput::from_javascript(
                "data[0] + data[131072] + data[262144]"
            ))
            .unwrap()
            .completion_string(),
        "51"
    );
}

#[test]
fn restored_symbol_roots_retain_keys_and_descriptions_after_donor_drop() {
    let mut donor = Runtime::builder().build().unwrap();
    donor.eval(SourceInput::from_javascript(
        "const registered = Symbol.for('shared-key'); const tags = { [Symbol.iterator]: 17, [registered]: 23 };",
    )).unwrap();
    donor.force_gc().unwrap();
    donor.force_gc().unwrap();
    let image = donor.capture_isolate_snapshot().unwrap();
    drop(donor);
    let mut restored = Runtime::from_isolate_snapshot(&image).unwrap();
    drop(image);
    restored.force_gc().unwrap();
    let result = restored.eval(SourceInput::from_javascript(
        "[tags[Symbol.iterator], tags[Symbol.for('shared-key')], Symbol.iterator.description, Symbol.keyFor(registered), registered.description].join(',')",
    )).unwrap();
    assert_eq!(
        result.completion_string(),
        "17,23,Symbol.iterator,shared-key,shared-key"
    );
}

#[test]
fn prototype_keys_stay_local_across_template_recapture() {
    let template = Runtime::builder()
        .build_template(
            SourceInput::from_javascript(
                "Array.prototype['clé'] = 17; const key = Symbol.for('shared'); Array.prototype[key] = 3;",
            ),
            "proto.js",
        )
        .unwrap();
    let mut a = template.build().unwrap();
    let mut b = template.build().unwrap();
    drop(template);
    a.eval(SourceInput::from_javascript(
        "Array.prototype['clé'] = 42; Array.prototype['左'] = 8; Array.prototype[key] = 4;",
    ))
    .unwrap();
    b.eval(SourceInput::from_javascript("Array.prototype['右'] = 9;"))
        .unwrap();
    // The first scavenge can keep freshly added keys in the nursery.
    // A second survival promotes them before the old-generation capture.
    a.force_gc().unwrap();
    a.force_gc().unwrap();
    let image = a.capture_isolate_snapshot().unwrap();
    drop(a);
    let mut restored = Runtime::from_isolate_snapshot(&image).unwrap();
    drop(image);
    for (runtime, expected) in [(&mut restored, "42,8,,4"), (&mut b, "17,,9,3")] {
        runtime.force_gc().unwrap();
        let result = runtime.eval(SourceInput::from_javascript(
            "const probe = []; [probe['clé'], probe['左'], probe['右'], probe[Symbol.for('shared')]].join(',')",
        )).unwrap();
        assert_eq!(result.completion_string(), expected);
    }
}

#[test]
fn warmed_library_methods_recover_the_compiled_register_window() {
    let template = Runtime::builder()
        .build_template(
            SourceInput::from_javascript(
                r#"
                // Keep the library nested so the donor must resolve lazy
                // records before capture, including under LazyNested.
                function makeLibrary() { return [
                    function(x) { return x.value + 1; },
                    function(x) { return (x.value + x.extra) * 2; }
                ]; }
                const lib = makeLibrary();
                for (const f of lib) f({value:1, extra:2});
                function makeCold() { return x => x.value + 3; }
                const cold = makeCold();
                "#,
            ),
            "library.js",
        )
        .unwrap();
    let mut first = template.build().unwrap();
    let mut second = template.build().unwrap();
    drop(template);
    for runtime in [&mut first, &mut second] {
        runtime.force_gc().unwrap();
        let output = runtime
            .eval(SourceInput::from_javascript(
                "const arg = {value:40, extra:2}; [lib[0](arg),lib[1](arg),cold(arg)].join(',')",
            ))
            .unwrap();
        assert_eq!(output.completion_string(), "41,84,43");
    }
}

#[test]
fn weak_keys_and_values_are_relocated_with_their_backing_store() {
    let template = Runtime::builder()
        .build_template(
            SourceInput::from_javascript(
                r#"
                const keys = [], weak = new WeakMap(), members = new WeakSet();
                const mixed = new WeakMap();
                const values = [undefined, null, true, -0, NaN, 1.5, "text", 12345678901234567890n];
                for (let i = 0; i < 48; i++) {
                    const key = {i};
                    keys.push(key);
                    weak.set(key, {key, count: i});
                    mixed.set(key, values[i % values.length]);
                    members.add(key);
                }
                "#,
            ),
            "weak.js",
        )
        .unwrap();
    let mut a = template.build().unwrap();
    let mut b = template.build().unwrap();
    drop(template);
    a.eval(SourceInput::from_javascript(
        "weak.get(keys[31]).count++; members.delete(keys[31]);",
    ))
    .unwrap();
    for (runtime, expected) in [(&mut a, "32,false"), (&mut b, "31,true")] {
        runtime.force_gc().unwrap();
        let result = runtime
            .eval(SourceInput::from_javascript(
                r#"
            for (const key of keys) {
                if (weak.get(key).key !== key) throw Error("identity");
                if (!mixed.has(key) || !Object.is(mixed.get(key), values[key.i % values.length])) {
                    throw Error("weak value");
                }
            }
            [weak.get(keys[31]).count, members.has(keys[31])].join(',')
            "#,
            ))
            .unwrap();
        assert_eq!(result.completion_string(), expected);
    }
}

#[test]
fn restored_native_descriptors_and_boxed_values_survive_collection() {
    let template = Runtime::builder()
        .build_template(
            SourceInput::from_javascript(
                r#"
                const key = Symbol("private");
                const boxed = Object("payload");
                boxed[key] = { count: 40 };
                Object.defineProperty(Math.abs, "name", { value: boxed });
                Object.defineProperty(Math.abs, "length", {
                    get() { return ++this.name[key].count; }
                });
                function probe() {
                    return [Math.abs.name.valueOf(), Math.abs.length, Math.abs(-7)].join("/");
                }
                "#,
            ),
            "native.js",
        )
        .unwrap();
    let mut first = template.build().unwrap();
    let mut second = template.build().unwrap();
    for (runtime, expected) in [(&mut first, "payload/41/7"), (&mut second, "payload/41/7")] {
        runtime.force_gc().unwrap();
        assert_eq!(
            runtime
                .call_global("probe", &[])
                .unwrap()
                .completion_string(),
            expected
        );
    }
    first.force_gc().unwrap();
    assert_eq!(
        first.call_global("probe", &[]).unwrap().completion_string(),
        "payload/42/7"
    );
}

#[test]
fn restored_inline_and_overflow_properties_keep_aliases_across_collection() {
    let template = Runtime::builder()
        .build_template(
            SourceInput::from_javascript(
                r#"
                const owner = { first: { n: 1 } };
                for (let i = 0; i < 48; i++) owner["k" + i] = { n: i };
                owner.alias = owner.first;
                Object.defineProperty(owner, "last", { get() { return this.k47; } });
                function read() {
                    return [owner.alias === owner.first, owner.first.n,
                            owner.k20.n, owner.last.n].join(",");
                }
                function update() {
                    owner.alias.n++;
                    owner.k47 = { n: 99 };
                }
                "#,
            ),
            "overflow.js",
        )
        .unwrap();
    let mut first = template.build().unwrap();
    let mut second = template.build().unwrap();
    drop(template);
    first.force_gc().unwrap();
    assert_eq!(
        first.call_global("read", &[]).unwrap().completion_string(),
        "true,1,20,47"
    );
    first.call_global("update", &[]).unwrap();
    first.force_gc().unwrap();
    second.force_gc().unwrap();
    assert_eq!(
        first.call_global("read", &[]).unwrap().completion_string(),
        "true,2,20,99"
    );
    assert_eq!(
        second.call_global("read", &[]).unwrap().completion_string(),
        "true,1,20,47"
    );
}

#[test]
fn accessor_pairs_share_captured_state_only_within_their_restored_isolate() {
    let template = Runtime::builder()
        .build_template(
            SourceInput::from_javascript(
                r#"
                function makeBox() {
                    let value = { n: 1 };
                    return {
                        get item() { return value; },
                        set item(next) { value = next; },
                        get alias() { return value; }
                    };
                }
                const box = makeBox();
                const pair = Object.getOwnPropertyDescriptor(box, "item");
                function update(n) { box.item = { n }; }
                function inspect() {
                    const desc = Object.getOwnPropertyDescriptor(box, "item");
                    return [desc.get === pair.get, desc.set === pair.set,
                            box.item === box.alias, box.item.n].join(",");
                }
                "#,
            ),
            "accessors.js",
        )
        .unwrap();
    let mut a = template.build().unwrap();
    let mut b = template.build().unwrap();
    drop(template);
    a.force_gc().unwrap();
    a.call_global("update", &[otter_runtime::CallArgument::Number(42.0)])
        .unwrap();
    for (runtime, expected) in [(&mut a, "true,true,true,42"), (&mut b, "true,true,true,1")] {
        runtime.force_gc().unwrap();
        assert_eq!(
            runtime
                .call_global("inspect", &[])
                .unwrap()
                .completion_string(),
            expected
        );
    }
}
