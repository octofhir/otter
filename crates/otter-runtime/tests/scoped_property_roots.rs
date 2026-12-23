//! Moving roots for reentrant JSON callbacks and property copying.
//!
//! # Contents
//! - Reused sibling slots, interrupted recursion and symbol-keyed assignment.
//!
//! # Invariants
//! - Reentry preserves every ancestor and the current callback receiver.
//! - A failed walk releases its handles before another walk starts.

#![forbid(unsafe_code)]

use otter_runtime::{Runtime, SourceInput};

#[test]
fn scoped_properties_survive_reentry_and_abrupt_completion() {
    let mut runtime = Runtime::builder().build().unwrap();
    let script = r#"
        const sibling = { n: 7 };
        const cycle = {};
        cycle.self = cycle;
        let failed = 0;
        try { JSON.stringify(cycle); } catch (error) { failed += error instanceof TypeError; }
        try { JSON.stringify([sibling], () => { throw 1 }); } catch (error) { failed += error; }
        const holder = { get items() { return [sibling, sibling]; } };
        const text = JSON.stringify(holder, function (key, value) {
            if (key === "n") {
                if (this !== sibling) throw "receiver";
                return JSON.parse(JSON.stringify({v: value})).v + 1;
            }
            return value;
        });
        const revived = JSON.parse(text, function (key, value, ctx) {
            if (key === "n") return ctx.source + JSON.stringify([value]);
            return value;
        });
        const sym = Symbol("late");
        const source = { get early() { return JSON.stringify(revived); }, [sym]: sibling };
        const copy = Object.assign({}, source);
        [failed, text, copy.early, copy[sym] === sibling].join("|")
    "#;
    let result = runtime
        .run_script(SourceInput::from_javascript(script), "file:///scoped.js")
        .unwrap();
    assert_eq!(
        result.completion_string(),
        r#"2|{"items":[{"n":8},{"n":8}]}|{"items":[{"n":"8[8]"},{"n":"8[8]"}]}|true"#
    );
}

#[test]
fn cached_method_keeps_aliased_arguments_and_receiver_across_reentry() {
    let mut runtime = Runtime::builder().build().unwrap();
    let script = r#"
        const obj = {
            check(a, b, c, d, e, f, g, h, i, j) {
                const nested = JSON.parse(JSON.stringify([a.id, j.id]));
                return this === obj && a === j && arguments[9] === a
                    && i === 8 && nested[0] === nested[1] ? nested[0] : -100;
            }
        };
        let sum = 0;
        for (let k = 0; k < 5; ++k) {
            const shared = { id: k };
            sum += obj.check(shared, 1, 2, 3, 4, 5, 6, 7, 8, shared);
        }
        sum;
    "#;
    let result = runtime
        .run_script(SourceInput::from_javascript(script), "file:///method.js")
        .unwrap();
    assert_eq!(result.completion_string(), "10");
}

#[test]
fn constructors_and_forwarded_calls_keep_their_roots() {
    let mut runtime = Runtime::builder().build().unwrap();
    let script = r#"
        const shared = {id: 9};
        const args = [shared,1,2,3,4,5,6,7,8,shared];
        class Base {
            constructor(a,b,c,d,e,f,g,h,i,j) {
                this.saved = JSON.parse(JSON.stringify(a));
                this.ok = new.target === Derived && a === shared && j === a
                    && i === 8 && arguments.length === 10;
            }
        }
        class Derived extends Base {
            constructor(spread) {
                if (spread) super(...args);
                else super(shared,1,2,3,4,5,6,7,8,shared);
            }
            check(a,b,c,d,e,f,g,h,i,j) {
                const x = JSON.stringify(this.saved);
                return this.ok && x === '{"id":9}' && a === shared && j === a && i === 8;
            }
        }
        const x = new Derived(...[true]);
        const y = new Derived(false);
        const f = x.check;
        let reads = 0;
        const sparse = {get 0() { ++reads; return shared; },8:8,9:shared,length:10};
        function empty() { return this === y && arguments.length === 0; }
        [x.check(...args), y.check(...args), f.call(x,shared,1,2,3,4,5,6,7,8,shared),
         f.apply(y,args), f.apply(x,sparse), reads, empty.apply(y,null), empty.call(y)].join("|")
    "#;
    let result = runtime
        .run_script(SourceInput::from_javascript(script), "file:///staging.js")
        .unwrap();
    assert_eq!(
        result.completion_string(),
        "true|true|true|true|true|1|true|true"
    );
}
