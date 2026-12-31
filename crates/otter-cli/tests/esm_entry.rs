//! Direct Node-style launches of ES modules.
//!
//! # Contents
//! - Entry metadata, path encoding and static and dynamic child modules.
//!
//! # Invariants
//! A script path passed after the entry stays an argument. The module's
//! hoisted functions and top-level body observe one metadata object.

use std::{fs, process::Command};

#[test]
fn esm_entry_identity_paths_and_arguments() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("two words");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("package.json"), r#"{"type":"module"}"#).unwrap();
    fs::write(dir.join("input.js"), "throw Error('executed an argument')").unwrap();
    fs::write(
        dir.join("child.js"),
        "export function readMeta() { return import.meta; } export const meta = import.meta;",
    )
    .unwrap();
    fs::write(dir.join("later.mjs"), "export default import.meta.main;").unwrap();
    fs::write(
        dir.join("main.js"),
        r#"
import { meta, readMeta } from './child.js';
function mainMeta() { return import.meta; }
if (mainMeta() !== import.meta || readMeta() !== meta || meta === import.meta)
  throw Error("unexpected metadata identity");
if (Object.getPrototypeOf(meta) !== null || import.meta.main !== true || meta.main !== false)
  throw Error("entry metadata");
if (import.meta.filename !== process.argv[1] || !meta.filename.endsWith("child.js") ||
    meta.dirname !== import.meta.dirname || !meta.dirname.endsWith("two words") ||
    !import.meta.url.includes("two%20words/main.js")) throw Error("file paths");
const part = "./later.mjs";
if ((await import(part)).default !== false) throw Error("dynamic import became main");
console.log(JSON.stringify(process.argv.slice(2)));
"#,
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_otter"))
        .current_dir(dir)
        .args(["main.js", "input.js", "--flag", "two words", "-pe", "-ep"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        r#"["input.js","--flag","two words","-pe","-ep"]"#
    );
}

#[test]
fn restricted_esm_checks_static_dynamic_and_file_url_dependencies() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let dep = dir.join("dep.mjs");
    fs::write(&dep, "export default 42").unwrap();
    let deny = format!("--deny-read={}", dep.display());
    let allow = format!("--allow-read={}", dep.display());
    let url = format!("file://{}", dep.display());
    for source in [
        "import x from './dep.mjs'; console.log(x)".to_owned(),
        "const key='./dep.mjs'; console.log((await import(key)).default)".to_owned(),
        format!("import x from '{url}'; console.log(x)"),
    ] {
        fs::write(dir.join("entry.mjs"), source).unwrap();
        for (flags, expected) in [
            (vec![], true),
            (vec!["--allow-env"], true),
            (vec![allow.as_str()], true),
            (vec![deny.as_str()], false),
            (vec!["--sandbox"], false),
        ] {
            let output = Command::new(env!("CARGO_BIN_EXE_otter"))
                .current_dir(&dir)
                .env_remove("OTTER_GRANT")
                .args(&flags)
                .arg("entry.mjs")
                .output()
                .unwrap();
            assert_eq!(output.status.success(), expected, "{flags:?} {output:?}");
            if expected {
                assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "42");
            } else {
                assert!(output.stdout.is_empty(), "{output:?}");
                assert!(
                    String::from_utf8_lossy(&output.stderr).contains("read"),
                    "{output:?}"
                );
            }
        }
    }
}
