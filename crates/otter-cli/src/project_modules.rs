//! Select the CommonJS module-loading root for a CLI file launch.
//!
//! # Contents
//! - [`root_for_entry`] finds the launched package or standalone entry's root.
//!
//! # Invariants
//! - A root is canonical and applies only to the module loader.
//! - A symlink used as the entry does not grant the tree containing its target.

use std::path::{Path, PathBuf};

pub(crate) fn root_for_entry(entry: &Path, process_cwd: Option<&Path>) -> Option<PathBuf> {
    let parent = entry.parent()?;
    let directory = if parent.as_os_str().is_empty() {
        std::env::current_dir().ok()?.canonicalize().ok()?
    } else {
        parent.canonicalize().ok()?
    };
    let cwd = match process_cwd {
        Some(cwd) => cwd.canonicalize().ok(),
        None if !parent.as_os_str().is_empty() => std::env::current_dir()
            .ok()
            .and_then(|cwd| cwd.canonicalize().ok()),
        None => None,
    };
    if let Some(cwd) = cwd
        && cwd.parent().is_some()
        && directory.starts_with(&cwd)
        && cwd.join("package.json").is_file()
    {
        return Some(cwd);
    }
    directory
        .ancestors()
        .find(|ancestor| ancestor.parent().is_some() && ancestor.join("package.json").is_file())
        .map(Path::to_path_buf)
        .or_else(|| directory.parent().is_some().then_some(directory))
}
