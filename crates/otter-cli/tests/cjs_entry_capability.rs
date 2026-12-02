//! CLI CommonJS module loading and its filesystem boundary.
//!
//! # Contents
//! - Local code and JSON dependencies through the CLI loader.
//! - Filesystem APIs, external dependencies and explicit denials.
//!
//! # Invariants
//! - The CLI's canonical project root grants source reads only.
//! - Explicit read denials and external symlink targets remain gated.

use std::process::Command;

fn otter(root: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_otter"));
    command.current_dir(root);
    command
}

#[test]
fn a_commonjs_entry_runs_without_a_read_capability() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        tmp.path().join("main.js"),
        "const assert = require('node:assert');\nassert.strictEqual(1 + 1, 2);\n",
    )
    .expect("write entry");

    let output = otter(tmp.path())
        .arg("run")
        .arg("main.js")
        .output()
        .expect("run entry");

    assert!(
        output.status.success(),
        "entry must not need `read`\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn commonjs_loads_project_modules_without_a_filesystem_grant() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("src")).expect("create src");
    std::fs::create_dir_all(tmp.path().join("node_modules/demo")).expect("create dependency");
    std::fs::write(tmp.path().join("package.json"), r#"{"private":true}"#).expect("write manifest");
    std::fs::write(
        tmp.path().join("node_modules/demo/package.json"),
        r#"{"name":"demo","main":"index.cjs"}"#,
    )
    .expect("write dependency metadata");
    std::fs::write(
        tmp.path().join("node_modules/demo/index.cjs"),
        "module.exports = require('./answer.json').value;",
    )
    .expect("write dependency");
    std::fs::write(
        tmp.path().join("node_modules/demo/answer.json"),
        r#"{"value":42}"#,
    )
    .expect("write JSON module");
    std::fs::write(tmp.path().join("private.txt"), "only for filesystem reads")
        .expect("write data");
    std::fs::write(
        tmp.path().join("src/main.cjs"),
        r#"
        const assert = require('node:assert');
        assert.strictEqual(require('demo'), 42);
        assert.throws(() => require('node:fs').readFileSync(__dirname + '/../private.txt'), /permission denied/i);
        assert.throws(() => require('../private.txt'), /permission denied/i);
        "#,
    )
    .expect("write entry");
    assert_run(tmp.path(), &["src/main.cjs"], true);
}

#[test]
fn explicit_denials_and_the_sandbox_gate_project_dependencies() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(tmp.path().join("dep.cjs"), "module.exports = 42;").expect("write dep");
    std::fs::write(tmp.path().join("main.cjs"), "require('./dep.cjs');").expect("write entry");
    assert_run(tmp.path(), &["main.cjs"], true);
    assert_run(tmp.path(), &["--deny-read=dep.cjs", "main.cjs"], false);
    assert_run(tmp.path(), &["--sandbox", "main.cjs"], false);
}

#[test]
fn external_dependencies_require_a_separate_read_grant() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let project = tmp.path().join("project");
    std::fs::create_dir(&project).expect("create project");
    std::fs::write(tmp.path().join("outside.cjs"), "module.exports = 42;").expect("write dep");
    std::fs::write(project.join("main.cjs"), "require('../outside.cjs');").expect("write entry");
    assert_run(&project, &["main.cjs"], false);
    let allow = format!("--allow-read={}", tmp.path().join("outside.cjs").display());
    assert_run(&project, &[&allow, "main.cjs"], true);
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(tmp.path().join("outside.cjs"), project.join("link.cjs"))
            .expect("link external dependency");
        std::fs::write(project.join("main.cjs"), "require('./link.cjs');").expect("write entry");
        assert_run(&project, &["main.cjs"], false);
    }
}

fn assert_run(root: &std::path::Path, args: &[&str], success: bool) {
    let output = otter(root).args(args).output().expect("run entry");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.success(), success, "{args:?}\n{stderr}");
    if !success {
        assert!(stderr.contains("permission denied"), "{stderr}");
    }
}
