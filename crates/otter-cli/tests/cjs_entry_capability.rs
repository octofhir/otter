//! CLI CommonJS module loading and its filesystem boundary.
//!
//! # Contents
//! - Local and installed CommonJS entries, including extensionless launchers.
//! - Filesystem APIs, external dependencies and explicit denials.
//!
//! # Invariants
//! - Trusted local entries can load dependencies outside the caller's project.
//! - With explicit permissions the project grant covers source reads only.
//! - Denials and the sandbox also apply to resolved symlink targets.

use std::process::Command;

fn otter(root: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_otter"));
    command.current_dir(root);
    command
}

#[test]
fn a_sandboxed_commonjs_entry_runs_without_a_read_capability() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        tmp.path().join("main.js"),
        "const assert = require('node:assert');\nassert.strictEqual(1 + 1, 2);\n",
    )
    .expect("write entry");

    let output = otter(tmp.path())
        .arg("--sandbox")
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
fn external_extensionless_launcher_loads_hoisted_dependencies() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let caller = tmp.path().join("caller");
    let modules = tmp.path().join("install/node_modules");
    let tool = modules.join("@scope/tool");
    let launcher = tool.join("bin/tool");
    std::fs::create_dir(&caller).unwrap();
    std::fs::create_dir_all(tool.join("bin")).unwrap();
    std::fs::create_dir_all(modules.join("hoisted")).unwrap();
    std::fs::write(
        tool.join("package.json"),
        r#"{"name":"@scope/tool","type":"module","bin":{"tool":"bin/tool"}}"#,
    )
    .unwrap();
    std::fs::write(tool.join("bin/package.json"), r#"{"type":"commonjs"}"#).unwrap();
    std::fs::write(
        modules.join("hoisted/package.json"),
        r#"{"name":"hoisted","main":"index.js"}"#,
    )
    .unwrap();
    std::fs::write(
        modules.join("hoisted/index.js"),
        "module.exports = 'hoisted';",
    )
    .unwrap();
    std::fs::write(
        &launcher,
        r#"#!/usr/bin/env node
        const assert = require('node:assert');
        assert.strictEqual(require('../package.json').name, '@scope/tool');
        assert.strictEqual(require('hoisted'), 'hoisted');
        "#,
    )
    .unwrap();

    let path = launcher.to_str().unwrap();
    assert_run(&caller, &[path], true);
    assert_run(&caller, &["run", path], true);
    assert_run(&caller, &["--sandbox", path], false);
    #[cfg(unix)]
    {
        let bin = modules.join(".bin");
        std::fs::create_dir(&bin).unwrap();
        std::os::unix::fs::symlink("../@scope/tool/bin/tool", bin.join("tool")).unwrap();
        assert_run(&caller, &[bin.join("tool").to_str().unwrap()], true);
    }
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
    assert_run(tmp.path(), &["--allow-env=NODE_ENV", "src/main.cjs"], true);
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
fn explicit_permissions_gate_external_dependencies_and_symlinks() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let project = tmp.path().join("project");
    std::fs::create_dir(&project).expect("create project");
    std::fs::write(project.join("package.json"), "{}").expect("write manifest");
    std::fs::write(tmp.path().join("outside.cjs"), "module.exports = 42;").expect("write dep");
    std::fs::write(project.join("main.cjs"), "require('../outside.cjs');").expect("write entry");
    assert_run(&project, &["main.cjs"], true);
    assert_run(&project, &["--deny-env=NODE_ENV", "main.cjs"], false);
    let allow = format!("--allow-read={}", tmp.path().join("outside.cjs").display());
    assert_run(&project, &[&allow, "main.cjs"], true);
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(tmp.path().join("outside.cjs"), project.join("link.cjs"))
            .expect("link external dependency");
        std::fs::write(project.join("main.cjs"), "require('./link.cjs');").expect("write entry");
        assert_run(&project, &["main.cjs"], true);
        assert_run(&project, &["--allow-read=.", "main.cjs"], false);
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
