//! Conditional constructor returns in an installed optimizing generation.
//!
//! # Contents
//! - Exercise the scalar path and the branch that exposes object identity.
//! - A reference may occupy either slot of the prepared constructor layout.
//! - Check the allocation miss recipe against the actual return instruction.
//!
//! # Invariants
//! - The guard precedes the branch. Only the object return may allocate.
//! - An inherited setter invalidates the prepared layout on both paths.
//! - Independent returns preserve layout and prototype across moving GC.
//!
//! # See also
//! - `otter-jit/src/graph/receiver_exit.rs` plans the terminal allocation.

#![cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]

#[path = "support/collecting_deopt.rs"]
mod collecting_deopt;
use otter_runtime::{JitArtifactFileName, SourceInput};

const WARM: &str = r#"
"use strict";
const subject=(function(){
    function Point(x,y) { this.x=x; this.y=y; }
    function maybePoint(x,keep) {
        const p=new Point(7,2);
        if (keep) return p;
        return p.x+p.y+x;
    }
    function other(x) { return x+2; }
    for (let i=0;i<5000;i++) new Point(i,2);
    let sum=0;
    const subjects=[maybePoint,other];
    for(let i=0;i<120000;i++) {
        const keep=(i&255)===0, subject=subjects[i&1];
        const value=subject(i&7,keep);
        sum+=keep ? value.x+value.y : value;
    }
    return {sum,maybePoint,Point};
})();
subject.sum;
"#;

const EXERCISE: &str = r#"
armMovingGc();
const a = subject.maybePoint(3, true);
const b = subject.maybePoint(4, true);
a.x = 23;
JSON.stringify([subject.maybePoint(10,false), a.x, b.x, b.y, a !== b,
    Object.getPrototypeOf(b) === subject.Point.prototype]);
"#;

const WARM_REF: &str = r#"
"use strict";
const subject = (function () {
    function Holder(x) { this.count = 2; this.item = x; }
    function maybeHolder(x,keep) {
        const holder = new Holder(x);
        if (keep) return holder;
        return holder.count;
    }
    function other() { return 2; }
    const values = [1, null, undefined, "x", 0.5, true, {}, [], {a:1}, {b:2}, {c:3}];
    for (let i=0;i<12000;i++) new Holder(values[i%values.length]);
    let sum=0;
    const subjects=[maybeHolder, other];
    for(let i=0;i<160000;i++) {
        const keep=(i&255)===0, fn=subjects[i&1];
        const value=fn(values[i%values.length],keep);
        sum+=keep ? value.count : value;
    }
    return {sum, maybeHolder, Holder};
})();
subject.sum;
"#;

const EXERCISE_REF: &str = r#"
armMovingGc();
const marker = { n: 88 };
const a = subject.maybeHolder(marker, true);
const b = subject.maybeHolder(marker, true);
a.item.n++;
JSON.stringify([subject.maybeHolder({}, false), a !== b, b.item === marker,
    b.item.n, a.count, Object.getPrototypeOf(a) === subject.Holder.prototype]);
"#;

#[test]
fn a_conditional_receiver_materializes_only_at_its_own_return() {
    check(
        "maybePoint",
        WARM,
        "1080000",
        EXERCISE,
        "[19,23,7,2,true,true]",
        (1, "literal"),
    );
}

#[test]
fn an_exposed_reference_uses_a_collector_updated_field_home() {
    check(
        "maybeHolder",
        WARM_REF,
        "320000",
        EXERCISE_REF,
        "[2,true,true,89,2,true]",
        (1, "stackSlot"),
    );
}

#[test]
fn the_first_initializer_can_hold_a_moving_reference() {
    let warm = WARM_REF.replace(
        "this.count = 2; this.item = x;",
        "this.item = x; this.count = 2;",
    );
    assert_ne!(warm, WARM_REF);
    let exercise = r#"
        const marker = { n: 88 };
        const before = subject.maybeHolder(marker, true);
        let calls = 0;
        Object.defineProperty(subject.Holder.prototype, "item", {
            set(value) { ++calls; this.saved = value; }
        });
        armMovingGc();
        const after = subject.maybeHolder(marker, true);
        const scalar = subject.maybeHolder(marker, false);
        JSON.stringify([before.item === marker, after.saved === marker,
            Object.hasOwn(after, "item"), after.count, scalar, calls]);
    "#;
    check(
        "maybeHolder",
        &warm,
        "320000",
        exercise,
        "[true,true,false,2,2,2]",
        (0, "stackSlot"),
    );
}

fn check(
    name: &str,
    warm: &str,
    sum: &str,
    exercise: &str,
    expected: &str,
    (slot, location): (usize, &str),
) {
    for stride in 1..=16 {
        let mut runtime = collecting_deopt::runtime_with_gc_switch(stride);
        let result = runtime
            .run_script(SourceInput::from_javascript(warm), "conditional:install")
            .unwrap();
        assert_eq!(result.completion_string(), sum);
        let installed = runtime.jit_code_generation_snapshot();
        let bundle = result
            .jit_artifacts()
            .unwrap()
            .bundles()
            .iter()
            .find(|b| {
                b.manifest().function_name() == name
                    && b.file(JitArtifactFileName::OptimizedIr).is_some()
                    && installed.iter().any(|g| {
                        g.current_entry && g.code_object_id == b.manifest().code_object_id()
                    })
            })
            .expect("installed standalone conditional return");
        let text = |file| std::str::from_utf8(bundle.file(file).unwrap().contents()).unwrap();
        let ir = text(JitArtifactFileName::OptimizedIr);
        assert!(
            ir.contains("result=partial")
                && !ir.contains("NewReceiver")
                && !ir.contains("StoreOwnField"),
            "{ir}"
        );
        assert_eq!(ir.matches("MaterializeReceiver").count(), 1, "{ir}");
        let branch = ir.find("Branch {").unwrap();
        assert!(ir.find("CheckReceiverPlan").unwrap() < branch);
        assert!(branch < ir.find("MaterializeReceiver").unwrap());
        let ret = text(JitArtifactFileName::Bytecode)
            .lines()
            .find(|line| line.contains(" Return ["))
            .unwrap();
        let mut words = ret.split_whitespace();
        let pc = words.next().unwrap().parse::<u32>().unwrap();
        let byte_pc = words
            .next()
            .unwrap()
            .strip_prefix("byte=")
            .unwrap()
            .parse::<u32>()
            .unwrap();
        let deopt: serde_json::Value =
            serde_json::from_str(text(JitArtifactFileName::Deopt)).unwrap();
        let exit = deopt["exits"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["reason"] == "receiverAllocationMiss")
            .unwrap();
        assert_eq!(exit["resumePcs"], serde_json::json!([pc]));
        let state = &deopt["frameStates"][exit["frameStateId"].as_u64().unwrap() as usize];
        assert_eq!(state["frames"][0]["bytePc"], byte_pc);
        assert_eq!(
            state["frames"][0]["slots"][0][1]["locationKind"],
            "virtualObject"
        );
        assert_eq!(
            state["virtualObjects"][0]["fields"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            state["virtualObjects"][0]["fields"][slot]["locationKind"],
            location
        );
        runtime.force_gc().unwrap();
        let result = runtime
            .run_script(
                SourceInput::from_javascript(exercise),
                "conditional:objects",
            )
            .unwrap();
        assert_eq!(result.completion_string(), expected, "stride {stride}");
    }
}
