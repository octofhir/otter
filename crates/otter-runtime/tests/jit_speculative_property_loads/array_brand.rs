//! Array identity across optimized tag checks and the full branded operation.
//!
//! # Contents
//! - Direct tag decisions and recovery for branded objects and proxies.
//!
//! # Invariants
//! - Only the array prototype itself has the brand. A revoked proxy throws.
//!
//! # See also
//! - [super::compare_with_entry_probes] records the exact generation entered.

use super::*;

#[test]
fn array_predicate_recovers_prototype_brand_and_proxy_semantics() {
    let run = compare_with_entry_probes(
        r#"
function arrayTest(x) {
    for (let i = 0; i < 4; ++i) {}
    return Array.isArray(x);
}
const ordinary = {}, array = [];
for (let i = 0; i < 3000; ++i) {
    if (arrayTest(i & 1 ? array : ordinary) !== !!(i & 1)) throw 1;
}
"#,
        r#"
const proto = Array.prototype;
const revoked = Proxy.revocable(proto, {});
revoked.revoke();
let caught = false;
const branded = arrayTest(proto);
try { arrayTest(revoked.proxy); } catch (e) { caught = e instanceof TypeError; }
[branded, arrayTest(Object.create(proto)), arrayTest(new Proxy(proto, {})), caught].join(',');
"#,
        "true,false,true,true",
        &[
            entry_probe("arrayTest", "String(arrayTest(array));", "true"),
            entry_probe("arrayTest", "String(arrayTest(ordinary));", "false"),
        ],
        &[],
    );
    let ir = &run.optimized_ir[&run.entry_probes[0]];
    assert!(ir.contains("IsArray"), "{ir}");
    assert!(
        run.optimizing_exits("arrayTest")
            .iter()
            .any(|(_, reason)| *reason == ExitReason::TypeMismatch)
    );
}
