//! Runtime regression coverage for binary view method ordering and receiver lifetimes.
//!
//! # Contents
//! - DataView coercions and Base64 getters can move the receiver before byte access.
//! - `fill` snapshots length before value/start/end coercion.
//! - A tracking view is revalidated when bound coercion shrinks past its offset.
//! - `set` checks source length against the initial target length.
//! - `copy_within` checks live bounds and controlled byte-copy completion.
//!
//! # Invariants
//! - Resizable buffers may change during user coercion without changing
//!   already-captured TypedArray lengths.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-%typedarray%.prototype.fill>
//! - <https://tc39.es/ecma262/#sec-%typedarray%.prototype.set>

use otter_runtime::{JitSelection, Runtime, SourceInput};

mod copy_within;
mod reverse;

fn run(source: &str) -> String {
    let mut rt = Runtime::builder().build().expect("runtime");
    rt.run_script(
        SourceInput::from_javascript(source),
        "<typed-array-fill-set-order>",
    )
    .expect("script")
    .completion_string()
    .to_string()
}

#[test]
fn fill_uses_initial_length_when_value_coercion_grows_buffer() {
    let completion = run(r#"
        const rab = new ArrayBuffer(1, { maxByteLength: 4 });
        const ta = new Int8Array(rab);
        const value = { valueOf() { rab.resize(4); return 123; } };
        ta.fill(value);
        Array.from(ta).join(",");
        "#);
    assert_eq!(completion, "123,0,0,0");
}

#[test]
fn fill_revalidates_tracking_views_after_shrink_even_for_empty_ranges() {
    for selection in [
        JitSelection::InterpreterOnly,
        JitSelection::Template,
        JitSelection::ProductionTiered,
    ] {
        let mut runtime = Runtime::builder().jit_selection(selection).build().unwrap();
        let result = runtime.run_script(SourceInput::from_javascript(
            "{ const buffer = new ArrayBuffer(4, {maxByteLength: 8}); const view = new Uint8Array(buffer, 2); let result; try { view.fill(7, {valueOf(){buffer.resize(1); return 0;}}); result = 'returned'; } catch(error) { result = error.name; } JSON.stringify([result, view.length]); }"
        ), "typed-fill-tracking-shrink.js").unwrap();
        assert_eq!(
            result.completion_string(),
            "[\"TypeError\",0]",
            "{selection:?}"
        );
    }
}

#[test]
fn set_array_like_rejects_growth_past_initial_target_length() {
    let completion = run(r#"
        const rab = new ArrayBuffer(4, { maxByteLength: 8 });
        const ta = new Int8Array(rab);
        const source = new Proxy({}, {
            get(_target, prop) {
                if (prop === "length") {
                    rab.resize(6);
                    return 6;
                }
                return 1;
            }
        });
        try {
            ta.set(source);
            "no throw";
        } catch (e) {
            e.name + ":" + Array.from(new Int8Array(rab)).join(",");
        }
        "#);
    assert_eq!(completion, "RangeError:0,0,0,0,0,0");
}

#[test]
fn set_array_like_shrink_after_length_snapshot_drops_oob_writes() {
    let completion = run(r#"
        const rab = new ArrayBuffer(4, { maxByteLength: 8 });
        const ta = new Int8Array(rab, 0, 4);
        for (let i = 0; i < 4; ++i) ta[i] = i * 2;
        const source = new Proxy({}, {
            get(_target, prop) {
                if (prop === "length") {
                    rab.resize(3);
                    return 1;
                }
                return 9;
            }
        });
        ta.set(source);
        Array.from(new Int8Array(rab)).join(",");
        "#);
    assert_eq!(completion, "0,2,4");
}

fn moving_view_runtime() -> Runtime {
    use otter_runtime::{
        RuntimeExtensionInstaller, RuntimeNativeCall, RuntimeNativeCtx, RuntimeNativeError,
        RuntimeValue, ValueWindow,
    };
    use std::sync::Arc;

    let installer = RuntimeExtensionInstaller::new(|realm| {
        realm.install_native_global_call(
            "moveView",
            1,
            RuntimeNativeCall::Dynamic(Arc::new(
                |ctx: &mut RuntimeNativeCtx<'_>, args: ValueWindow<'_>, _: ValueWindow<'_>| {
                    let offset = || {
                        args.first()
                            .and_then(|v| v.as_raw_gc())
                            .map(|raw| raw.offset())
                    };
                    let before = offset();
                    ctx.interp_mut()
                        .force_gc()
                        .map_err(|_| RuntimeNativeError::InvalidOperand)?;
                    Ok(RuntimeValue::boolean(before != offset()))
                },
            )),
        )
    });
    Runtime::builder()
        .extension_installer(installer)
        .build()
        .unwrap()
}

#[test]
fn data_view_reloads_after_index_and_value_coercion() {
    let result = moving_view_runtime()
        .run_script(
            SourceInput::from_javascript(
                r#"
        let moves = 0;
        let view;
        function moving(value) {
            return { valueOf() {
                if (moveView(view)) ++moves;
                return value;
            }};
        }
        const buffer = new ArrayBuffer(12);
        view = new DataView(buffer, 2);
        view.setUint16(moving(0), 0x1234);
        view = new DataView(buffer, 2);
        const first = view.getUint16(moving(0));
        view = new DataView(buffer, 2);
        view.setUint16(0, moving(6789), true);
        const second = view.getUint16(0, true);
        view = new DataView(buffer, 2);
        view.setBigInt64(2, moving(-42n));
        [first, second, view.getBigInt64(2), moves].join(':');
    "#,
            ),
            "data-view-moving-coercions.js",
        )
        .unwrap();
    assert_eq!(result.completion_string(), "4660:6789:-42:4");
}

#[test]
fn base64_options_move_the_view_before_read_and_write() {
    let result = moving_view_runtime()
        .run_script(
            SourceInput::from_javascript(
                r#"
        let moves = 0;
        let calls = 0;
        let view;
        const options = {
            get alphabet() {
                ++calls;
                if (moveView(view)) ++moves;
                return 'base64';
            }
        };
        view = new Uint8Array([1, 2, 3]);
        const encoded = view.toBase64(options);
        view = new Uint8Array(3);
        const count = view.setFromBase64(encoded, options);
        [encoded, view.toHex(), count.read, count.written, calls, moves].join(':');
    "#,
            ),
            "base64-moving-options.js",
        )
        .unwrap();
    assert_eq!(result.completion_string(), "AQID:010203:4:3:2:2");
}
