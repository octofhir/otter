//! CLI coverage for the Node-compatible HTTP/2 module.
//!
//! # Contents
//! - Multiplexed loopback requests for ordinary file launches and scoped grants.
//! - Denied listen and dial under sandbox and environment-only permissions.
//!
//! # Invariants
//! The test uses the production module loader and host event loop. Every
//! connection stays on loopback and no run inherits a permission grant.

use std::process::Command;

fn run(source: &str, args: &[&str], completion: &str) {
    let tmp = tempfile::tempdir().expect("temporary directory");
    std::fs::write(tmp.path().join("main.mjs"), source).expect("write test");
    let output = Command::new(env!("CARGO_BIN_EXE_otter"))
        .current_dir(tmp.path())
        .env_remove(otter_runtime::GRANT_VAR)
        .args(["--timeout", "15"])
        .args(args)
        .arg("main.mjs")
        .output()
        .expect("run test");

    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains(completion),
        "Otter {args:?} expected {completion:?}, got {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn node_http2_multiplexes_streams_over_loopback() {
    let source = include_str!("fixtures/node_http2.mjs");
    let completion = "HTTP/2 streams verified";
    run(source, &[], completion);
    run(source, &["run"], completion);
    run(source, &["--allow-net=127.0.0.1", "run"], completion);
}

#[test]
fn node_http2_checks_the_network_grant() {
    let source = r#"
import assert from 'node:assert/strict';
import { once } from 'node:events';
import { connect, createServer } from 'node:http2';
assert.throws(() => connect('http://127.0.0.1:1'), /network access denied/);
const server = createServer();
const denied = once(server, 'error');
server.listen(0, '127.0.0.1');
const [error] = await denied;
assert.match(error.message, /network access denied/);
assert.equal(server.address(), null);
console.log('HTTP/2 denied');
"#;
    run(source, &["--sandbox", "run"], "HTTP/2 denied");
    run(source, &["--allow-env=LANG"], "HTTP/2 denied");
}
