//! Moving-GC coverage for Proxy `[[Set]]` trap arguments.
//!
//! # Contents
//! - A Proxy reached through an ordinary prototype chain.
//! - A trap that forwards through `Reflect.set` with the original receiver.
//! - Direct proxy writes, strict rejection and a primitive prototype setter.
//!
//! # Invariants
//! - Key allocation cannot stale the proxy, value, or receiver arguments.
//! - The forwarded write creates the property on the original receiver.
//! - Neither a rejected write nor reentry can replay a trap.
//!
//! # See also
//! - The VM named store driver and ordinary Set implementation.

use otter_runtime::{JitSelection, Runtime, SourceInput};

#[test]
fn proxy_set_key_allocation_preserves_the_receiver_on_every_tier() {
    for selection in [
        JitSelection::InterpreterOnly,
        JitSelection::Template,
        JitSelection::ProductionTiered,
    ] {
        let mut runtime = Runtime::builder()
            .jit_selection(selection)
            .build()
            .expect("runtime");
        let result = runtime
            .run_script(
                SourceInput::from_javascript(
                    r#"
const prototype = {};
let traps = 0;
Object.setPrototypeOf(prototype, new Proxy({}, {
  set(target, key, value, receiver) {
    traps++;
    return Reflect.set(target, key, value, receiver);
  }
}));
const receiver = Object.create(prototype);
receiver.payload = 73;
let directCalls = 0;
let identities = true;
const item = { id: 19 };
const direct = new Proxy({}, {
  set(target, key, value, actual) {
    directCalls++;
    const churn = Array.of({ key }, { value }, { actual });
    identities = identities && churn[1].value === item && churn[2].actual === direct;
    return key === "accepted";
  }
});
direct.accepted = item;
direct.refused = item;
let rejected = false;
try {
  (function () { "use strict"; direct.refused = item; })();
} catch (error) {
  rejected = error instanceof TypeError;
}
let scalar;
Object.defineProperty(Number.prototype, "scalarWrite", {
  set(value) { "use strict"; scalar = [typeof this, this, value === item]; }
});
(27).scalarWrite = item;
JSON.stringify([traps, receiver.payload, Object.hasOwn(receiver, "payload"),
                directCalls, identities, rejected, scalar]);
"#,
                ),
                "step10-proxy-set-receiver.js",
            )
            .expect("Proxy set receiver");
        assert_eq!(
            result.completion_string(),
            r#"[1,73,true,3,true,true,["number",27,true]]"#,
            "{selection:?}"
        );
    }
}
