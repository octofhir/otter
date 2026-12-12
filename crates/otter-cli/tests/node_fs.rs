//! CLI coverage for the active `node:fs` hosted module.
//!
//! # Contents
//! - Read/write access for trusted local files, directly and through `run`.
//! - Scoped permissions and sandbox denials.
//!
//! # Invariants
//! - The CLI installs active hosted modules on the same runtime path as normal
//!   file execution.
//! - Any explicit permission flag leaves ungranted operations disabled.

use std::process::Command;

use serde_json::Value;

fn otter_command(root: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_otter"));
    command.current_dir(root);
    command
}

fn assert_success(output: std::process::Output) {
    assert!(
        output.status.success(),
        "otter failed with {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn node_fs_read_requires_a_grant_in_restricted_runs() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let data = tmp.path().join("data.txt");
    std::fs::write(&data, "secret").expect("write data");
    std::fs::write(
        tmp.path().join("main.ts"),
        format!(
            r#"
import {{ readFileSync }} from "node:fs";
readFileSync({path:?}, "utf8");
"#,
            path = data.to_string_lossy()
        ),
    )
    .expect("write main");

    for flag in ["--sandbox", "--allow-write=.", "--deny-read=data.txt"] {
        assert_denied(tmp.path(), flag);
    }
}

#[test]
fn node_fs_write_requires_a_grant_in_restricted_runs() {
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        tmp.path().join("main.ts"),
        r#"
import { writeFileSync } from "node:fs";
writeFileSync("data.txt", "secret", "utf8");
"#,
    )
    .expect("write main");
    for flag in ["--sandbox", "--allow-read", "--deny-write=data.txt"] {
        assert_denied(tmp.path(), flag);
        assert!(!tmp.path().join("data.txt").exists());
    }
}

fn assert_denied(root: &std::path::Path, flag: &str) {
    let output = otter_command(root)
        .arg("--json")
        .arg(flag)
        .arg("run")
        .arg("main.ts")
        .output()
        .expect("run denied fs");

    assert!(
        !output.status.success(),
        "expected failure for {flag}\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope: Value = serde_json::from_slice(&output.stderr).expect("json diagnostic");
    assert_eq!(envelope["error"]["kind"], "runtime");
    assert_eq!(envelope["error"]["diagnostic"]["code"], "UNCAUGHT");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("permission denied"),
        "{flag}: {envelope}"
    );
}

#[test]
fn node_fs_read_write_works_for_trusted_local_files() {
    assert_read_write(&[]);
    assert_read_write(&["run"]);
}

#[test]
fn node_fs_read_write_respects_cli_allow_flags() {
    assert_read_write(&["--allow-read=.", "--allow-write=.", "run"]);
}

fn assert_read_write(args: &[&str]) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let data = tmp.path().join("data.txt");
    std::fs::write(
        tmp.path().join("main.ts"),
        format!(
            r#"
import {{ existsSync, readFileSync, writeFileSync }} from "node:fs";
writeFileSync({path:?}, "hello", "utf8");
function fail() {{ process.exit(61); }}
if (!existsSync({path:?})) fail();
if (readFileSync({path:?}, "utf8") !== "hello") fail();
"#,
            path = data.to_string_lossy()
        ),
    )
    .expect("write main");

    let output = otter_command(tmp.path())
        .args(args)
        .arg("main.ts")
        .output()
        .expect("run allowed fs");
    assert_success(output);
    assert_eq!(std::fs::read_to_string(data).expect("read data"), "hello");
}
