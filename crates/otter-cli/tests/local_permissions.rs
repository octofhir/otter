//! Host permissions of a local file launch.
//!
//! # Contents
//! - Ordinary files, package scripts and explicit restrictions.
//!
//! # Invariants
//! - The CLI chooses trust before JavaScript starts. Script arguments never
//!   affect host grants. Explicit permission switches replace the defaults.
//!
//! # See also
//! - `node_fs`, `node_http2` and `cjs_entry_capability` exercise resource APIs.

use std::{path::Path, process::Command};

fn launch(root: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_otter"))
        .current_dir(root)
        .env_remove("OTTER_GRANT")
        .env("OTTER_TEST_GREETING", "hello")
        .env("OTTER_TEST_SECRET", "filtered")
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn file_and_package_script_can_launch_a_process_and_read_the_environment() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("package.json"),
        r#"{"scripts":{"hello":"node main.cjs"}}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("main.cjs"),
        r#"
        const assert = require("node:assert/strict");
        assert.equal(process.env.OTTER_TEST_GREETING, "hello");
        assert.equal(process.env.OTTER_TEST_SECRET, undefined);
        const result = require("node:child_process").spawnSync(
          process.execPath, ["-e", "console.log('child')"], {encoding:"utf8"});
        assert.equal(result.status, 0);
        assert.equal(result.stdout.trim(), "child");
        console.log("ok");
        "#,
    )
    .unwrap();
    for args in [
        &["main.cjs", "--sandbox"][..],
        &["run", "main.cjs"],
        &["run", "hello"],
    ] {
        let output = launch(root, args);
        assert!(output.status.success(), "{args:?} {output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "ok");
    }
}

#[test]
fn restricted_modes_do_not_inherit_the_local_grant() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = "console.log(process.env.OTTER_TEST_GREETING === 'hello')";
    std::fs::write(root.join("main.cjs"), source).unwrap();
    for args in [
        &["--sandbox", "main.cjs"][..],
        &["--allow-read", "main.cjs"],
        &["--deny-env=OTTER_TEST_GREETING", "main.cjs"],
        &["-e", source, "main.cjs"],
    ] {
        let output = launch(root, args);
        assert!(output.status.success(), "{args:?} {output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "false");
    }
    let output = launch(
        root,
        &["--allow-all", "--deny-env=OTTER_TEST_GREETING", "main.cjs"],
    );
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn local_worker_entry_uses_the_childs_read_permission() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("child.mjs"), "postMessage(42)").unwrap();
    std::fs::write(
        root.join("main.mjs"),
        r#"
        const options = process.argv[2] === 'narrow'
            ? {otter: {capabilities: {read: false}}} : {};
        const worker = new Worker("./child.mjs", options);
        worker.onmessage = e => { console.log(e.data); worker.terminate(); };
        worker.onerror = () => { console.log('blocked'); worker.terminate(); };
        "#,
    )
    .unwrap();
    for (args, expected) in [
        (&["main.mjs"][..], "42"),
        (&["--sandbox", "main.mjs"], "blocked"),
        (&["main.mjs", "narrow"], "blocked"),
    ] {
        let result = launch(root, args);
        assert!(result.status.success(), "{args:?} {result:?}");
        assert_eq!(
            String::from_utf8_lossy(&result.stdout).trim(),
            expected,
            "{args:?} {result:?}"
        );
    }
}

#[test]
fn restricted_launch_never_installs_dependencies() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir(root.join("dep")).unwrap();
    std::fs::write(
        root.join("dep/package.json"),
        r#"{"name":"dep","version":"1.0.0"}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("package.json"),
        r#"{
        "name":"app","dependencies":{"dep":"file:dep"},
        "otter":{"run":{"verifyDependencies":"install"}}
    }"#,
    )
    .unwrap();
    std::fs::write(root.join("main.mjs"), "console.log('ran')").unwrap();
    let output = launch(root, &["--sandbox", "main.mjs"]);
    assert!(output.status.success(), "{output:?}");
    assert!(!root.join("node_modules").exists());
    assert!(!root.join("otter.lock").exists());
}
