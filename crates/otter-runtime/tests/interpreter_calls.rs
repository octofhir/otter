//! End-to-end contracts for plain and instrumented JS calls.
//!
//! # Contents
//! Recursive windows, incoming arguments, lexical receivers, binding effects,
//! mixed captured and indexed loops, computed fields, iterator publication,
//! lexical captures, literal prototype selection, inline object and array literals, methods and pre-shaped constructors.
//! Constructor cases compare actual canonical allocation counts and exercise
//! prototype roots, traps and derived overflow stores.
//!
//! # Invariants
//! The instrumented interpreter observes every opcode. The plain path must
//! return identical effects and charge identical logical work and depth.
//!
//! # See also
//! The VM's call-window tests inspect the published continuations directly.

use otter_runtime::{
    JitSelection, Runtime, SourceInput,
    inspect::{StepEvent, StepTracer},
};

struct Trace;
impl StepTracer for Trace {
    fn on_step(&mut self, _: &StepEvent<'_>) {}
}

fn compare(source: &str) -> [u64; 2] {
    let counts = [false, true].map(|trace| {
        let mut rt = Runtime::builder()
            .jit_selection(JitSelection::InterpreterOnly)
            .build()
            .unwrap();
        if trace {
            rt.set_tracer(Some(Box::new(Trace)));
        }
        let before = rt.execution_stats().jit_receiver_alloc_canonical;
        rt.reset_work_budget_stats();
        rt.run_script(SourceInput::from_javascript(source), "calls.js")
            .unwrap();
        let s = rt.work_budget_stats();
        (
            (
                s.work_units_executed - s.gc_work_units,
                s.bytecode_calls,
                s.construct_calls,
                s.max_stack_depth_observed,
            ),
            rt.execution_stats().jit_receiver_alloc_canonical - before,
        )
    });
    assert_eq!(counts[0].0, counts[1].0);
    counts.map(|(_, canonical)| canonical)
}

#[test]
fn direct_successors_preserve_comparison_and_keyed_effect_order() {
    compare(
        r#"
        function walk(source, key) {
            let count = 0;
            for (let i = 0; i < 4; ++i) {
                const current = source[key];
                if (current == i) ++count;
                if (current !== i && i !== 3) throw i;
            }
            return count;
        }
        let reads = 0, conversions = 0;
        const source = {get item() {
            const i = reads++;
            if (i !== 3) return i;
            return {valueOf() { ++conversions; return i; }};
        }};
        if (walk(source, "item") !== 4 || reads !== 4 || conversions !== 1) throw 4;
        "#,
    );
}

#[test]
fn numeric_loop_commits_each_store_before_coercion_and_backedge() {
    compare(
        r#"
        function exercise() {
            let scale = 2, conversions = 0;
            function mix(a, b, c) {
                for (let i = 0; i < a.length; ++i) {
                    c[i] = a[i] * scale + b[i];
                    scale += 1;
                    a[i] = c[i] - scale;
                }
            }
            const a = [1, 2, 3], b = [4, 5, 6], c = [0, 0, 0];
            mix(a, b, c);
            if (a.join() !== "3,7,13" || c.join() !== "6,11,18") throw 1;
            b[1] = { valueOf() {
                if (++conversions !== 1 || c[0] !== 19 || scale !== 6) throw 2;
                scale = 10;
                return 0.5;
            }};
            mix(a, b, c);
            if (conversions !== 1 || scale !== 12 ||
                a.join() !== "13,31.5,137" || c.join() !== "19,42.5,149") throw 3;
        }
        exercise();
    "#,
    );
}

#[test]
fn recursive_calls_cross_the_window_limit_and_resume_after_effects() {
    compare(
        r#"
        function rec(n) { return n === 0 ? 1 : 1 + rec(n-1); }
        function withEffect(n,log) {
            if (n === 0) { log.push(10); return 4; }
            return 1 + withEffect(n-1,log);
        }
        function fail(n) { if (n===0) throw 23; return 1+fail(n-1); }
        const log=[];
        for(let i=0;i<5;i++){
            if (rec(7)!==8 || rec(27)!==28 || withEffect(13,log)!==17) throw 1;
            try { fail(17); throw 2; } catch(e) { if(e!==23)throw e; } finally { log.push(i); }
        }
        if(log.join()!=="10,0,10,1,10,2,10,3,10,4")throw 3;
    "#,
    );
}

#[test]
fn local_loops_publish_updated_parameters_at_coercions_and_throws() {
    compare(
        r#"
        function sum(a, n) {
            let s = 0;
            while (n > 0) s += a[--n];
            return s;
        }
        function change(x, next) {
            do {
                ++x;
                if (x === 42) return x;
                x = next;
            } while (true);
        }
        function outer(x, next) { const result = change(x, next); return result; }
        let conversions = 0;
        const next = { valueOf() {
            if (++conversions % 3 === 0) throw this;
            return 41;
        }};
        const a = [2, 3, 5, 7];
        for (let i = 1; i <= 18; ++i) {
            if (sum(a, 4) !== 17 || sum(a, 0) !== 0) throw 1;
            try {
                if (outer(0, next) !== 42 || i % 3 === 0) throw 2;
            } catch (e) {
                if (e !== next || i % 3 !== 0) throw e;
            }
            if (conversions !== i) throw 3;
        }
    "#,
    );
}

#[test]
fn length_loops_observe_array_growth_and_only_skip_unshadowable_reads() {
    compare(
        r#"
        function size(a) { return a.length; }
        function sum(a) {
            let total = 0;
            for (let i = 0; i < a.length; i++) total += a[i];
            return total;
        }
        const a = [2, 5];
        for (let i = 0; i < 12; ++i) {
            if (size(a) !== i + 2 || sum(a) !== 7 + i || size("a😀") !== 3) throw 1;
            a.push(1);
        }
        let reads = 0;
        const view = new Uint8Array([5, 9]);
        Object.defineProperty(view, "length", { get() { ++reads; return 1; } });
        if (size(view) !== 1 || sum(view) !== 5 || reads !== 3) throw 2;
        Object.defineProperty(a, 0, {get() { ++reads; a.length = 1; return 7; }});
        if (sum(a) !== 7 || reads !== 4) throw 3;
    "#,
    );
}

#[test]
fn getters_arguments_and_selected_methods_run_once_in_source_order() {
    compare(
        r#"
        let events="";
        function read(o){return o.k}
        function first(a){return a}
        function constant(){return 3.75}
        function self(){return this}
        function selected(x){events+="c";return this.n+x}
        const o={k:4,n:6,m:selected,self};
        function arg(){events+="a";o.m=first;return 5}
        for(let i=0;i<12;i++){
            o.m=selected;
            if (o.m(1)!==7 || o.m(arg())!==11 || o.m(9)!==9)throw 1;
            if (first()!==undefined || first(1,2)!==1 || constant()!==3.75 || o.self()!==o)throw 2;
            if (read(o)!==4) throw 3;
        }
        if(events!=="cac".repeat(12))throw 4;
        events="";
        Object.defineProperty(o,"k",{get(){events+="g";return 10}});
        Object.defineProperty(o,"m",{get(){events+="m";return selected}});
        if(read(o)!==10 || o.m((events+="a",6))!==12 || events!=="gmac")throw 5;
    "#,
    );
}

#[test]
fn nested_methods_share_live_fields_and_publish_before_getters() {
    compare(
        r#"
        function invoke(o, v) { const result = o.m(v); return result; }
        function plus(v) { return this.n + v; }
        function minus(v) { return this.n - v; }
        const proto = {m: plus};
        const inherited = Object.create(proto);
        inherited.n = 7;
        const own = {n: 10, m: plus};
        for (let i = 0; i < 20; ++i) {
            own.m = i % 2 ? plus : minus;
            proto.m = i % 2 ? minus : plus;
            const delta = i % 2 ? i : -i;
            if (invoke(own, i) !== 10 + delta || invoke(inherited, i) !== 7 - delta) throw 1;
        }
        let reads = 0;
        Object.defineProperty(proto, "m", {
            get() {
                if (this !== inherited) throw 2;
                if (++reads === 2) throw this;
                return plus;
            }
        });
        if (invoke(inherited, 3) !== 10) throw 3;
        try { invoke(inherited, 4); throw 4; }
        catch (e) { if (e !== inherited) throw e; }
        own.m = 5;
        try { invoke(own, 5); throw 5; }
        catch (e) { if (!(e instanceof TypeError)) throw e; }
        if (reads !== 2) throw 6;
    "#,
    );
}

#[test]
fn constructor_windows_omit_only_finalized_unobserved_activations() {
    for (body, fields) in [
        ("function Row(a, b) {}", false),
        (
            "function Row(a, b) { this.left = a; this.right = b; this.tag = 7; }",
            true,
        ),
    ] {
        let [plain, traced] = compare(&format!(
            r#"
            {body}
            const rows = [];
            for (let i = 0; i < 24; ++i) {{
                let x = {{i}};
                x = i % 2 ? new Row(x) : new Row(x, x, 99);
                if (!(x instanceof Row)) throw 1;
                rows.push(x);
            }}
            if (new Set(rows).size !== rows.length) throw 2;
            for (let i = 0; i < rows.length; ++i) {{
                const row = rows[i];
                if (Object.keys(row).join(",") !== ({fields} ? "left,right,tag" : "")) throw 3;
                if ({fields} && (row.left.i !== i || row.tag !== 7 ||
                    row.right !== (i % 2 ? undefined : row.left))) throw 4;
            }}
        "#
        ));
        assert_eq!(traced, 24);
        assert!((7..=24).contains(&plain));
        if std::env::var_os("OTTER_GC_STRESS").is_none() {
            assert!(plain < traced, "{body}: no direct receiver allocation");
        }
    }
}

#[test]
fn constructor_factories_resume_at_the_first_uncommitted_effect() {
    compare(
        r#"
        function Row(a, b) { this.a = a; this.b = b; }
        function factory(C, x) {
            const first = new C(x);
            const second = new C(x, first);
            x.see(first, second);
            return second;
        }
        function wrap(C, x) { const result = factory(C, x); return result; }
        let observations = 0, setters = 0;
        for (let i = 0; i < 22; ++i) {
            if (i === 15) Object.defineProperty(Row.prototype, "b", {
                set(v) { ++setters; this.saved = v; }
            });
            const token = {
                see(first, second) {
                    ++observations;
                    if (this !== token || first === second || first.a !== token ||
                        second.a !== token) throw 1;
                    const name = i < 15 ? "b" : "saved";
                    if (!Object.hasOwn(first, name) || first[name] !== undefined ||
                        second[name] !== first) throw 2;
                    if (i % 4 === 1) throw second;
                }
            };
            let result;
            try {
                result = wrap(Row, token);
                if (i % 4 === 1) throw 3;
            } catch (e) {
                if (i % 4 !== 1) throw e;
                result = e;
            }
            if (!(result instanceof Row) || result.a !== token) throw 4;
        }
        if (observations !== 22 || setters !== 14) throw 5;
    "#,
    );
}

#[test]
fn constructor_fields_follow_actuals_and_invalidate_on_setter_installation() {
    compare(
        r#"
        function Pair(a,b){this.x=a;this.y=b}
        function Empty(){}
        function Replace(){this.a=1;return {b:2}}
        function Primitive(){this.a=1;return 42}
        const obj={v:3};
        for(let i=0;i<16;i++){
            const p=new Pair(obj,i);
            if(p.x!==obj || p.y!==i || new Pair(5).y!==undefined || !(new Empty() instanceof Empty))throw 1;
        }
        let count=0;
        Object.defineProperty(Pair.prototype,"x",{set(v){this.z=v;count++}});
        let p=new Pair(7,8);
        if(p.x!==undefined || p.z!==7 || p.y!==8 || count!==1)throw 2;
        Pair.prototype={};
        p=new Pair(9,10);
        if(p.x!==9 || p.y!==10 || count!==1 || new Replace().b!==2 || new Primitive().a!==1)throw 3;
        class Derived extends Pair {constructor(){super(3,4);this.t=new.target}}
        const d=new Derived();
        if (d.x!==3 || d.y!==4 || d.t!==Derived)throw 4;
    "#,
    );
}

#[test]
fn constructor_plans_follow_root_changes_and_preserve_partial_setter_effects() {
    compare(
        r#"
        "use strict";
        function Row(a,b) { this.left = a; this.right = b; this.end = 17; }
        const first = Row.prototype, second = {}, item = { n: 7 };
        let seen = 0;
        for (const proto of [first, second, first]) {
            Row.prototype = proto;
            for (let i = 0; i < 12; i++) {
                const row = new Row(item, i);
                if (Object.getPrototypeOf(row) !== proto || row.left !== item ||
                    row.right !== i || row.end !== 17) throw 1;
            }
        }
        Object.defineProperty(first, "right", { set(v) {
            if (this.left !== item || Object.hasOwn(this,"end")) throw 2;
            seen++;
            this.v = v;
        }});
        const caught = new Row(item, 11);
        if (caught.v !== 11 || caught.end !== 17 || Object.hasOwn(caught, "right") || seen !== 1) throw 3;
        let traps = 0;
        const factory = new Proxy(Row, { construct(target, args) {
            traps++;
            target.prototype = second;
            return Reflect.construct(target, args);
        }});
        const normal = new factory(item, 19);
        if (normal.right !== 19 || normal.left !== item || seen !== 1 || traps !== 1 ||
            Object.getPrototypeOf(normal) !== second) throw 4;
        Row.prototype = first;
        const again = new Row(item, 13);
        if (again.v !== 13 || seen !== 2) throw 5;
        "#,
    );
}

#[test]
fn constructor_observes_each_proxy_prototype_get_across_reentry_and_throw() {
    compare(
        r#"
        function Row(value) { this.value = value; this.done = 1; }
        const first = {}, second = {};
        const token = { n: 17 };
        let reads = 0, writes = 0;
        Object.defineProperty(second, "value", { set(v) {
            if (Object.hasOwn(this, "done")) throw 1;
            this.redirected = v;
            writes++;
        }});
        const via = new Proxy(function Target() {}, {
            get(target, key, receiver) {
                if (key !== "prototype") return Reflect.get(target, key, receiver);
                const n = ++reads;
                if (n === 13) throw token;
                const nested = new Row({ n });
                if (nested.value.n !== n || nested.done !== 1) throw 2;
                return n <= 10 ? first : second;
            }
        });
        for (let i = 1; i <= 16; ++i) {
            try {
                const row = Reflect.construct(Row, [token], via);
                if (row.done !== 1 || i === 13) throw 3;
                if (i <= 10) {
                    if (Object.getPrototypeOf(row) !== first || row.value !== token) throw 4;
                } else if (Object.getPrototypeOf(row) !== second ||
                    row.redirected !== token || Object.hasOwn(row, "value")) throw 5;
            } catch (e) {
                if (e !== token || i !== 13) throw e;
            }
            if (reads !== i) throw 6;
        }
        if (writes !== 5) throw 7;
    "#,
    );
}

#[test]
fn constructor_stores_keep_reference_identity_across_the_inline_boundary() {
    let body = (0..66)
        .map(|slot| format!("this.f{slot}=value;"))
        .collect::<String>();
    compare(&format!(
        r#"
        function Wide(value) {{ {body} }}
        const old = [];
        for (let i=0; i<12; i++) {{
            const value = {{i}};
            const row = new Wide(value);
            if (Object.keys(row).length !== 66 || row.f0 !== value ||
                row.f63 !== row.f64 || row.f65 !== row.f0) throw 1;
            old.push(row);
        }}
        for (let i=0; i<old.length; i++) {{
            if (old[i].f65.i !== i || old[i].f0 !== old[i].f65) throw 2;
        }}
    "#
    ));
}

#[test]
fn constructor_reserves_derived_capacity_without_publishing_future_keys() {
    let stores = (1..=66)
        .map(|slot| format!("this.d{slot} = token;"))
        .collect::<String>();
    compare(&format!(
        r#"
        function Base(token) {{ this.first = token; }}
        class Derived extends Base {{
            constructor(token) {{
                super(token);
                {stores}
                this.target = new.target;
            }}
        }}
        const rows = [];
        for (let i = 0; i < 12; ++i) {{
            const row = new Derived({{i}});
            if (row.first !== row.d66 || row.d63 !== row.d64 ||
                row.target !== Derived || Object.keys(row).length !== 68) throw 1;
            rows.push(row);
        }}
        let seen = 0;
        Object.defineProperty(Derived.prototype, "d64", {{ set(token) {{
            if (this.first !== token || this.d63 !== token ||
                Object.hasOwn(this, "d65") || Object.hasOwn(this, "target")) throw 2;
            this.observed = token;
            if (++seen === 1) throw token;
        }} }});
        const token = {{i:99}};
        try {{ new Derived(token); throw 3; }} catch (e) {{ if (e !== token) throw 4; }}
        const next = new Derived(token);
        if (seen !== 2 || next.observed !== token || Object.hasOwn(next, "d64") ||
            next.d65 !== token || next.target !== Derived || rows[7].d64.i !== 7) throw 5;
    "#
    ));
}

#[test]
fn indexed_runs_hand_off_getters_conversions_and_receiver_changes_once() {
    compare(
        r#"
        let events = "";
        function pair(a, b, i) { return a[i] + a[i+1] + b[i] }
        function nested(a, i) { return a[i][i+1] }
        function add(a, i) { return a[i] + 1 }
        const a = [2, 3], b = [11, 13];
        for (let i=0; i<12; i++) {
            if (pair(a,b,0) !== 16 || nested([b],0) !== 13) throw 1;
            if (add(a,0) !== 3 || add(new Int32Array([7]),0) !== 8) throw 2;
        }
        const hole = [2,,4];
        const proto = Object.create(Array.prototype, {
            1: { get() { events += "g"; b[0]++; return 5 } }
        });
        Object.setPrototypeOf(hole, proto);
        if (pair(hole,b,0) !== 19 || events !== "g") throw 3;
        a[0] = { valueOf() { events += "v"; a[1]=99; return 30 } };
        if (add(a,0) !== 31 || a[1] !== 99 || events !== "gv") throw 4;
        Object.defineProperty(a, 1, { get() { events += "t"; throw 42 } });
        try { add(a,1); throw 5 } catch(e) { if (e!==42) throw e }
        if (events !== "gvt") throw 6;
    "#,
    );
}

#[test]
fn captured_reads_keep_tdz_and_constructor_bindings_at_the_faulting_frame() {
    compare(
        r#"
        let hits = 0;
        function outer() {
            function load() { return value + 0.25 }
            try { load(); throw 1 } catch (e) {
                if (!(e instanceof ReferenceError)) throw e;
                hits++;
            }
            let value = 2;
            if (load() !== 2.25) throw 2;
            return load;
        }
        class Base {}
        class Derived extends Base {
            constructor() {
                try { this.x; throw 3 } catch(e) {
                    if (!(e instanceof ReferenceError)) throw e;
                    hits++;
                }
                super();
                this.target = new.target;
            }
        }
        for (let i=0; i<8; i++) {
            if (outer()() !== 2.25 || new Derived().target !== Derived) throw 4;
        }
        if (hits !== 16) throw 5;
    "#,
    );
}

#[test]
fn captured_and_global_stores_keep_their_original_effect_order() {
    compare(
        r#"
        "use strict";
        let total=0, reads=0;
        const fixed=4;
        Object.defineProperty(globalThis, "effect", {
            get(){ ++reads; return total; }, configurable:true
        });
        function make() {
            let local=0;
            return function step(n) {
                local+=n;
                total+=local;
                return effect;
            };
        }
        const step=make();
        for(let i=1;i<=12;i++){
            if(step(1)!==i*(i+1)/2 || reads!==i) throw 1;
        }
        function late(){ absentAtStart=(globalThis.absentAtStart=8,9); }
        try { late(); throw 2; } catch(e) { if(!(e instanceof ReferenceError))throw e; }
        if(absentAtStart!==8) throw 3;
        late();
        if(absentAtStart!==9) throw 4;
        function write(){ fixed=1; }
        try { write(); throw 5; } catch(e){ if(!(e instanceof TypeError))throw e; }
        if(fixed!==4) throw 6;
        function probe(){ return stillInTDZ; }
        try { probe(); throw 7; } catch(e){ if(!(e instanceof ReferenceError))throw e; }
        let stillInTDZ=19;
        if(probe()!==19)throw 8;
    "#,
    );
}

#[test]
fn captured_slot_faults_publish_before_throwing() {
    compare(
        r#"
        function check() {
            function update(v) { captured=v; return captured; }
            function read() { return captured; }
            for(let i=0;i<6;i++) {
                for(const op of [read, update]){
                    try { op(i); throw 1; } catch(e) {
                        if(!(e instanceof ReferenceError) || !e.message.includes("captured"))throw e;
                    }
                }
            }
            let captured;
            if(update(19)!==19 || read()!==19)throw 2;
        }
        check();
        let count=0;
        class Base { constructor(){ this.n=++count; } }
        class Derived extends Base {
            constructor() {
                const bind=()=>super(), get=()=>this;
                try { get(); throw 3; } catch(e) { if(!(e instanceof ReferenceError))throw e; }
                const first=bind();
                try { bind(); throw 4; } catch(e) { if(!(e instanceof ReferenceError))throw e; }
                if(get()!==first || get().n!==count-1)throw 5;
            }
        }
        for(let i=0;i<5;i++) new Derived();
        if(count!==10)throw 6;
    "#,
    );
}

#[test]
fn callable_templates_preserve_kind_after_lazy_body_resolution() {
    compare(
        r#"
        const proto = Object.getPrototypeOf;
        const ordinary = Function.prototype;
        const generator = proto(function*(){});
        const asynchronous = proto(async function(){});
        const both = proto(async function*(){});
        if (generator === ordinary || asynchronous === ordinary || both === ordinary ||
            generator === asynchronous || generator === both || asynchronous === both) throw 1;
        function factory(x) {
            return [function(){return x}, ()=>this, function*(){yield x},
                    async function(){return x}, async ()=>this, async function*(){yield x}];
        }
        let prior;
        for (let i=0; i<6; i++) {
            const token = {i}, row = factory.call(token, i);
            if (proto(row[0]) !== ordinary || proto(row[1]) !== ordinary ||
                proto(row[2]) !== generator || proto(row[3]) !== asynchronous ||
                proto(row[4]) !== asynchronous || proto(row[5]) !== both) throw 2;
            if (row[0]() !== i || row[1]() !== token || row[2]().next().value !== i) throw 3;
            if (!(row[3]() instanceof Promise) || !(row[4]() instanceof Promise) ||
                proto(row[5]()) !== row[5].prototype) throw 4;
            if (prior && (prior[0]() !== i-1 || prior[1]().i !== i-1 || prior[2] === row[2])) throw 5;
            prior=row;
        }
    "#,
    );
}

#[test]
fn arrows_keep_lexical_receivers_and_targets_across_nested_publication() {
    compare(
        r#"
        function capture() { "use strict"; return ()=>this; }
        const box={read:capture(), primitive:capture.call(12)};
        const marker={};
        const alternate=capture.call(marker);
        for(let i=0;i<12;i++){
            if(box.read()!==undefined || box.primitive()!==12 || alternate()!==marker)throw 1;
        }
        let reads=0;
        function Maker() {
            this.n=0;
            this.self=()=>this;
            this.target=()=>new.target;
            const update=(obj)=>{
                this.n+=1;
                const value=obj.read;
                if(value!==this || new.target!==Other)throw 2;
                return this.n;
            };
            this.call=(obj)=>update(obj);
        }
        function Other(){}
        const instance=Reflect.construct(Maker,[],Other);
        const from={self:instance.self,target:instance.target,run:instance.call};
        const getter={get read(){reads++; if(reads%3===0)throw marker; return instance;}};
        for(let i=1;i<=12;i++){
            if(from.self()!==instance || from.target()!==Other)throw 3;
            try {
                if(from.run(getter)!==i || i%3===0)throw 4;
            } catch(e) { if(e!==marker || i%3!==0)throw e; }
            if(instance.n!==i || reads!==i)throw 5;
        }
        try { new from.target(); throw 6; } catch(e) { if(!(e instanceof TypeError))throw e; }
    "#,
    );
}

#[test]
fn nested_argument_windows_read_actuals_and_publish_before_prototype_access() {
    compare(
        r#"
        function inner(a,b){
            "use strict";
            a=-1; b=-2;
            return arguments[0]+arguments[2]+arguments.length;
        }
        function outer(x,y,z){ return inner(y,z,x); }
        function zero(a,b){ "use strict"; b=6; return arguments.length; }
        function duplicate(a,a) { a++; return arguments[0]*10+arguments[1]; }
        function short(a,b){ b=81; return arguments[1]; }
        for(let i=0;i<12;i++) {
            if(outer(3,i,50)!==i+6 || zero()!==0 || zero(1,2,3,4)!==4)throw 1;
            if(duplicate(2,7)!==28 || short(13)!==undefined)throw 2;
        }
        let count=0, last;
        function cold(a,k) {
            "use strict";
            a=999;
            const before=arguments[0];
            const observed=arguments[k];
            return before + observed + arguments[0] + arguments.length;
        }
        Object.defineProperty(Object.prototype,"17",{
            configurable:true,
            get(){
                ++count;
                if(this===last || this.length!==2)throw 3;
                last=this;
                this[0]=100;
                this.length=5;
                return 10;
            }
        });
        try {
            for(let i=0;i<9;i++) {
                if(cold(i,17)!==i+115 || count!==i+1)throw 4;
            }
        } finally { delete Object.prototype["17"]; }
    "#,
    );
}

#[test]
fn array_iteration_rechecks_return_and_keeps_the_open_next() {
    compare(
        r#"
        function sum(a) {
            let total = 0;
            for (const x of a) total += x;
            return total;
        }
        function first(a) { for (const x of a) return x; }
        for (let i=0; i<12; i++) {
            if (sum([3,5]) !== 8 || first([8,9]) !== 8) throw 1;
        }
        const proto = Object.getPrototypeOf([][Symbol.iterator]());
        const saved = proto.next;
        let gets = 0, calls = 0, closes = 0;
        const a = [2, 4, 6];
        Object.defineProperty(a, 1, {get() {
            gets++;
            proto.next = function() { calls++; return {done:true}; };
            return 4;
        }});
        if (sum(a) !== 12 || gets !== 1 || calls !== 0) throw 2;
        if (sum([3]) !== 0 || calls !== 1) throw 3;
        proto.next = saved;
        const b = [11, 12];
        Object.defineProperty(b, 0, {get() {
            proto.return = function() {
                if (this.next().value !== 12) throw 4;
                closes++;
                return {};
            };
            return 11;
        }});
        if (first(b) !== 11 || closes !== 1) throw 5;
        delete proto.return;
        if (sum([4,5]) !== 9) throw 6;
    "#,
    );
}

#[test]
fn indexed_loops_release_storage_on_calls_stores_and_resize() {
    compare(
        r#"
        function sum(a, b) {
            let n = 0, i = 0;
            for (const x of a) n += x + b[i++];
            return n;
        }
        function change(a, b, f) {
            const x = a[0] + b[1];
            f();
            const y = b[0];
            b[0] = 19;
            return x + y + b[0];
        }
        const buf = new ArrayBuffer(10, {maxByteLength: 20});
        const a = new Uint16Array(buf, 2, 2);
        const b = new Uint16Array(buf, 2);
        a[0] = 3; a[1] = 7;
        for (let i = 0; i < 12; i++) {
            if (sum([10, 22], a) !== 42) throw 1;
        }
        if (change(a, b, () => buf.resize(5)) !== 32) throw 2;
        if (a[0] !== undefined || b[0] !== 19 || b[1] !== undefined) throw 3;
        buf.resize(10);
        // Shrinking to five bytes retained the low byte of the second
        // element at offset four. Growing restores its high byte as zero.
        if (a[1] !== 7 || sum([1, 2], a) !== 29) throw 4;
        const shared = new SharedArrayBuffer(8);
        const left = new Uint32Array(shared);
        const right = new Uint32Array(shared);
        left[0] = 1; left[1] = 2;
        function alias(x, y) { return x[0] + y[1] + x[1] + y[0]; }
        if (alias(left, right) !== 6) throw 5;
        const list = [2, 7, 9];
        let visits = 0;
        for (const x of list) {
            visits += x;
            if (x === 2) list.length = 1;
        }
        if (visits !== 2) throw 6;
    "#,
    );
}

#[test]
fn nested_captures_and_indexed_views_rebind_after_reentry() {
    compare(
        r#"
        function make(start) {
            let bias = start;
            function makeInner(left, right) {
                function run() {
                    let total = 0;
                    for (let i = 0; i < left.length; i++) {
                        total += left[i] + right[i] + bias;
                    }
                    return total;
                }
                return [run, function(n) { bias = n; }];
            }
            return makeInner;
        }
        const a = [1,2,3];
        const b = new Uint8Array([4,5,6]);
        const [run, change] = make(1)(a,b);
        for (let i=0; i<12; ++i) if (run() !== 24) throw 1;
        let count = 0;
        Object.defineProperty(a, 1, {get() {
            count++;
            change(10);
            b[2] = 7;
            return 2;
        }});
        if (run() !== 43 || count !== 1) throw 2;
        if (run() !== 52 || count !== 2) throw 3;
    "#,
    );
}

#[test]
fn computed_fields_keep_exact_keys_and_resume_a_miss_once() {
    compare(
        r#"
        "use strict";
        function update(o,k,v) { o[k] = v; return o[k]; }
        const a = {x:0}, b = {y:1,x:2};
        for (let i=0; i<16; i++) {
            const target = i % 2 ? a : b;
            if (update(target, "x", i) !== i || target.x !== i) throw 1;
        }
        let effects = "";
        const parent = {
           set x(v) { effects += "s"; this.actual = v; },
           get x() { effects += "g"; return this.actual; }
        };
        const child = Object.create(parent);
        const token = {alive:42};
        if (update(child, "x", token) !== token || effects !== "sg") throw 2;
        Object.defineProperty(a, "x", {writable:false});
        try { update(a, "x", 54); throw 3; } catch(e) { if (!(e instanceof TypeError)) throw e; }
        const key = {[Symbol.toPrimitive](){effects += "k"; return "x";}};
        if (update(child, key, token) !== token || effects !== "sgkskg") throw 4;
        const s = Symbol("x"), other = Symbol("x");
        function write(o, k, v) { o[k] = v; return o[k]; }
        for (let i=0; i<6; i++) {
            const dest = i % 2 ? b : a;
            if (write(dest, s, token) !== token) throw 5;
        }
        if (write(b, other, 19) !== 19 || b[s] !== token || b.x !== 14) throw 6;
        function index(o, k, v) { o[k]=v; return o[k]; }
        if (index(b, 3, token) !== token || index(b, "3", 1) !== 1 || b[3] !== 1) throw 7;
    "#,
    );
}

#[test]
fn builtin_windows_revalidate_identity_and_publish_before_growth_or_inherited_get() {
    compare(
        r#"
        function queue(a,v) {
            const n = a.push(v);
            const first = a.shift();
            return [n,first,a.pop()];
        }
        function update(map,set,k,v) {
            if (map.set(k,v) !== map) throw 1;
            return map.has(k) && set.has(k) && map.get(k) === v;
        }
        const a = [], map = new Map(), set = new Set();
        for (let i=0;i<35;i++) {
            a.push(i);
            const v = {i};
            const result = queue(a,v);
            if (result[0] !== 2 || result[1] !== i || result[2] !== v || a.length) throw 2;
            set.add(i);
            if (!update(map,set,i,v) || !update(map,set,i,{i})) throw 3;
        }
        let count = 0;
        map.get = function(k) { count++; return k; };
        if (update(map,set,0,{}) || count !== 1) throw 4;
        function take(x) {return x.pop();}
        for (let i=0;i<9;i++) if (take([1,i]) !== i) throw 5;
        const p = Object.create(Array.prototype);
        Object.defineProperty(p, 1, {get(){ count++; return 42; }});
        const b = [0,,];
        Object.setPrototypeOf(b, p);
        if (take(b) !== 42 || count !== 2 || b.length !== 1) throw 6;
        const saved = Array.prototype.pop;
        Array.prototype.pop = function() { count++; return 55; };
        try {
            if (take([0]) !== 55 || count !== 3) throw 7;
        } finally { Array.prototype.pop = saved; }
    "#,
    );
}

#[test]
fn shared_lookup_starts_do_not_override_virtual_own_properties() {
    compare(
        r#"
        const shared = {lastIndex:44};
        const map = new Map();
        const rx = /a/g;
        Object.setPrototypeOf(map, shared);
        Object.setPrototypeOf(rx, shared);
        function read(o) { return o.lastIndex; }
        for (let i=0;i<12;i++) {
            rx.lastIndex = i;
            if (read(map) !== 44 || read(rx) !== i) throw 1;
        }
        let visits = 0;
        Object.defineProperty(shared, "lastIndex", { get() { visits++; return this === map ? 55 : 99; } });
        if (read(map) !== 55 || read(rx) !== 11 || read(map) !== 55 || visits !== 2) throw 2;
        const a = [1,2];
        a.tag = 8;
        function tag(x){ return x.tag; }
        if (tag(a) !== 8 || tag(a) !== 8) throw 3;
        a.tag = 9;
        if (tag(a) !== 9) throw 4;
    "#,
    );
}

#[test]
fn resolved_writes_keep_loaded_identity_and_live_collection_order() {
    compare(
        r#"
        function update(set,map,k) {
            if (set.add(k) !== set || set.add(k) !== set || map.set(k,k) !== map) throw 1;
            if (!set.delete(k) || set.delete(k) || !map.delete(k) || map.delete(k)) throw 2;
            set.add(k);
            map.set(k, k);
        }
        const set = new Set([0]), map = new Map([[0,0]]);
        const s = set.keys(), m = map.keys();
        if (s.next().value !== 0 || m.next().value !== 0) throw 3;
        for (let i=0;i<33;i++) {
            const k = {i};
            update(set,map,k);
            if (s.next().value !== k || m.next().value !== k) throw 4;
        }
        if (set.size !== 34 || map.size !== 34) throw 5;
        const a = [0];
        let calls = 0;
        function swap(o, name) { o[name] = function(){ calls++; }; return 42; }
        if (map.set(9,swap(map,"set")) !== map || map.get(9) !== 42) throw 6;
        if (a.push(swap(a,"push")) !== 2 || a[1] !== 42 || calls) throw 7;
        map.set(1,2);
        a.push(3);
        if (calls !== 2 || a.length !== 2 || map.has(1)) throw 8;
    "#,
    );
}

#[test]
fn captured_loop_bindings_and_derived_arrows_survive_publication() {
    compare(
        r#"
        function make(n) {
            "use strict";
            const result=[];
            for (let i=0;i<n;++i) {
                let x={i};
                result.push([()=>[i,x,this,new.target], v=>{x=v;}]);
            }
            return result;
        }
        const receiver={};
        const items=make.call(receiver,14);
        for (let i=0;i<items.length;i++) {
            const f=items[i][0], v=f();
            if (v[0]!==i || v[1].i!==i || v[2]!==receiver || v[3]!==undefined) throw 1;
            items[i][1](receiver);
            if (f()[1]!==receiver) throw 2;
        }
        const constructed=new make(3);
        if (constructed[1][0]()[3]!==make) throw 3;
        class Parent {}
        class Child extends Parent {
            constructor(){
                const arrow=()=>[this,new.target];
                try { arrow(); throw 4; } catch(e){ if (!(e instanceof ReferenceError)) throw e; }
                super();
                this.arrow=arrow;
            }
        }
        const child=new Child();
        if (child.arrow()[0]!==child || child.arrow()[1]!==Child) throw 5;
        function tdz(){
            const read=()=>v;
            try { read(); throw 6; } catch(e){ if (!(e instanceof ReferenceError)) throw e; }
            let v=receiver;
            return read;
        }
        if (tdz()()!==receiver) throw 7;
    "#,
    );
}

#[test]
fn array_literal_groups_preserve_holes_aliased_inputs_and_private_copies() {
    compare(
        r#"
        function literals(x,y) {
            const a = [1,2,3], b = [1,"x",true,null], c = [];
            c.push(x);
            return [[x,,y,x],a,b,c];
        }
        let last;
        for (let i=0;i<40;i++) {
            const x = i%3===0 ? -0 : i%3===1 ? {i} : i;
            const y = i%2 ? 1.25 : i;
            const r = literals(x,y);
            const a=r[0], b=r[1], c=r[2];
            if (a.length!==4 || 1 in a || !Object.is(a[0],x) || a[2]!==y || !Object.is(a[3],x)) throw 1;
            if (b[0]!==1 || b[2]!==3 || c[1]!=="x" || c[2]!==true || c[3]!==null) throw 2;
            if (!Object.is(r[3][0],x) || r[3].length!==1) throw 3;
            b[0]=x; c[1]=y;
            if (last && (last[1]===b || last[2]===c || last[2][1]!==last[0][2])) throw 4;
            last=r;
        }
    "#,
    );
}

#[test]
fn nested_literals_keep_aliases_when_the_caller_publishes_or_throws() {
    compare(
        r#"
        function pair(x, y) { return {first:y, second:x, again:y}; }
        function record(x, y, abrupt) {
            const empty = {};
            const result = pair(pair(x,y),empty);
            if (abrupt) throw result;
            return result;
        }
        let last;
        for (let i=0; i<48; i++) {
            const x = i%2 ? {i} : i;
            const y = {prev:last};
            let r;
            try { r = record(x,y,i%3 === 0); if (i%3 === 0) throw 1; }
            catch (e) { if (i%3 !== 0) throw e; r = e; }
            if (r.first !== r.again || r.first === last || Object.hasOwn(r.first,"i")) throw 2;
            if (r.second.first !== y || r.second.again !== y || r.second.second !== x) throw 3;
            if (y.prev !== last || Object.getPrototypeOf(r.first) !== Object.prototype) throw 4;
            r.first.i=i;
            last=r.first;
        }
    "#,
    );
}

#[test]
fn cached_additions_and_projected_stores_publish_before_inherited_effects() {
    compare(
        r#"
        const proto = {};
        let visits = 0, seen;
        function put(o, v) { o.x = v; return o; }
        function keyed(o,k,v) { o[k] = v; return o; }
        function write(o,v) { o.tag = v; return o.tag; }
        const a = [], f = function() {};
        a.tag = f; f.tag = a;
        for (let i=0;i<30;i++) {
            const o = Object.create(proto);
            const v = {i};
            if (put(o,v).x !== v || keyed(Object.create(proto),"x",v).x !== v) throw 1;
            if (write(a,v) !== v || write(f,v) !== v) throw 2;
        }
        Object.defineProperty(proto,"x",{set(v){ visits++; seen=this; this.value=v; }});
        const first = Object.create(proto), second = Object.create(proto);
        if (put(first,a).value !== a || seen !== first || visits !== 1) throw 3;
        if (keyed(second,"x",f).value !== f || seen !== second || visits !== 2) throw 4;
        if (Object.hasOwn(first,"x") || Object.hasOwn(second,"x")) throw 5;
        Object.defineProperty(f,"tag",{set(v){visits++; throw v;}});
        try { write(f,first); throw 6; } catch(e) { if (e !== first || visits !== 3) throw 7; }
        if (write(a,second) !== second) throw 8;
    "#,
    );
}

#[test]
fn numeric_words_survive_holes_and_in_place_widening() {
    compare(
        r#"
        function verify(a) {
            for (let i = 0; i < 2; ++i) {
                if (1 / a[0] !== -Infinity || a[1] === a[1] ||
                    2 in a || a[2] !== undefined || a[3] !== 1.25 ||
                    a[64] !== 2147483648 || 63 in a) throw 'numeric word';
                a[4] = { round: i };
                if (a[4].round !== i) throw 'object word';
            }
        }
        const a = [-0, NaN, , 1.25];
        a[64] = 2147483648;
        verify(a);
    "#,
    );
}

#[test]
fn dense_reads_release_storage_before_effects_and_recheck_the_receiver() {
    compare(
        r#"
        function sum(a, b, i) {
            const alias = a;
            const first = a[i] + alias[i + 1];
            a = b;
            return first + a[i] + a[i + 1];
        }
        const a = [1, 2, 3], b = [10, 20];
        if (sum(a, b, 0) !== 33) throw "receiver";
        let effects = 0;
        const key = { valueOf() { effects++; a.length = 1; a[1] = 9; return 2; } };
        function read(x, n) { return x[0] + n + x[1]; }
        if (read(a, key) !== 12 || effects !== 1) throw "coercion";
        const proto = Object.create(Array.prototype);
        Object.defineProperty(proto, "1", { get() { effects++; this[2] = 40; return 5; } });
        const holey = [3, , 7];
        Object.setPrototypeOf(holey, proto);
        function three(x) { return x[0] + x[1] + x[2]; }
        if (three(holey) !== 48 || effects !== 2) throw "prototype";
    "#,
    );
}

#[test]
fn nested_windows_keep_original_actuals_and_clear_reused_formals() {
    compare(
        r#"
        function leaf(a, b, c) {
            "use strict";
            a = 50;
            if (arguments.length === 1) {
                if (b !== undefined || c !== undefined) throw "stale formal";
                return arguments[0];
            }
            return arguments[0] + b + c + arguments[3];
        }
        function parent(x) {
            return leaf(x, x + 1, x + 2, x + 3) + leaf(x);
        }
        for (let i = 0; i < 20; i++) {
            if (parent(i) !== 5 * i + 6) throw "actuals";
        }
    "#,
    );
}

#[test]
fn recursive_literal_and_string_inputs_survive_publication_and_coercion() {
    compare(
        r#"
        let conversions = 0;
        const end = { toString() { conversions++; return "end"; } };
        function wrap(n, text) {
            if (!n) return { value: text + end };
            const next = text + " long enough for a rope 🐾";
            return { before: text, child: wrap(n - 1, next), after: next };
        }
        for (let run = 0; run < 3; run++) {
            let node = wrap(12, "start");
            let expected = "start";
            for (let i = 0; i < 12; i++) {
                if (node.before !== expected) throw "caller";
                expected += " long enough for a rope 🐾";
                if (node.after !== expected) throw "child";
                node = node.child;
            }
            if (node.value !== expected + "end" || conversions !== run + 1) throw "effect";
        }
    "#,
    );
}

#[test]
fn register_loop_charges_only_executed_words_across_jumps_and_exits() {
    compare(
        r#"
        function sum(a, skip) {
            let total = 0;
            for (let i = 0; i < a.length; i += 2) {
                if (i === skip) continue;
                const pair = a[i] + a[i + 1];
                a[i] = pair;
                total += pair;
            }
            return total + "!";
        }
        const a = [1, 2, 3, 4, 5, 6];
        if (sum(a, 2) !== "14!" || a[2] !== 3 || a[4] !== 11) throw 1;
        let caught = false;
        try {
            sum([1, 2, 3, { valueOf() { throw 42; } }], -1);
        } catch (e) {
            caught = e === 42;
        }
        if (!caught) throw 2;
        "#,
    );
}

#[test]
fn failed_children_land_at_the_call_and_finally_runs_once() {
    compare(
        r#"
        const token = {};
        let effects = "";
        function leaf() { effects += "L"; throw token; }
        function middle() {
            try { return leaf(); }
            finally { effects += "F"; }
        }
        const receiver = {
            get value() { effects += "G"; return middle(); },
            method() { effects += "M"; return middle(); }
        };
        function test(which) {
            try {
                if (which) return receiver.value;
                return receiver.method();
            } catch (e) {
                if (e !== token) throw e;
                effects += "C";
                return 7;
            } finally { effects += "E"; }
        }
        if (test(true) !== 7 || test(false) !== 7 || effects !== "GLFCEMLFCE") throw effects;
        "#,
    );
}

#[test]
fn protocol_throw_does_not_resume_the_abandoned_conversion() {
    compare(
        r#"
        let calls = 0;
        const bad = { valueOf() { calls++; throw bad; } };
        const good = { valueOf() { calls++; return 9; } };
        function read(values) {
            let sum = 0;
            for (let i = 0; i < values.length; i++) {
                try { sum += +values[i]; }
                catch (e) { if (e !== bad) throw e; sum += 1; }
            }
            return sum;
        }
        if (read([bad, good, bad, good]) !== 20 || calls !== 4) throw calls;
        "#,
    );
}
