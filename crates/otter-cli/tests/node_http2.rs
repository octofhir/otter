//! CLI coverage for the Node-compatible HTTP/2 module.
//!
//! # Contents
//! - Multiplexed requests through a real loopback listener.
//! - Denied listen and dial before a transport is opened.
//!
//! # Invariants
//! The test uses the production module loader and host event loop.

use std::process::Command;

fn run(source: &str, allow_loopback: bool) -> std::process::Output {
    let tmp = tempfile::tempdir().expect("temporary directory");
    std::fs::write(tmp.path().join("main.mjs"), source).expect("write test");
    let mut command = Command::new(env!("CARGO_BIN_EXE_otter"));
    command.current_dir(tmp.path()).args(["--timeout", "15"]);
    if allow_loopback {
        command.arg("--allow-net=127.0.0.1");
    }
    command
        .args(["run", "main.mjs"])
        .output()
        .expect("run test")
}

fn assert_success(output: std::process::Output) {
    assert!(
        output.status.success(),
        "Otter failed: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn node_http2_multiplexes_streams_over_loopback() {
    let output = run(include_str!("fixtures/node_http2.mjs"), true);
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("HTTP/2 streams verified"),
        "stream completion was never reached: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_success(output);
}

#[test]
fn node_http2_checks_the_network_grant() {
    assert_success(run(
        r#"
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
        "#,
        false,
    ));
}
