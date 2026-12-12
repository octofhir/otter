//! Restart-on-change runs.
//!
//! `otter watch <target>` runs a target and runs it again whenever a project
//! source file changes. The run happens in a child process rather than in this
//! one: a program under development leaves state behind — open handles,
//! registered globals, a half-built module graph — and the only restart that
//! is reliably clean is a fresh process.
//!
//! # Contents
//! - [`WatchArgs`] — the command's arguments.
//! - [`run_watch`] — the watch loop.
//!
//! # Invariants
//! - Every restart uses the same permission switches. The target and its
//!   arguments follow a literal `--` and cannot grant the child permissions.
//! - Exactly one child runs at a time. A change during a run replaces that
//!   run; it never starts a second one alongside it.
//! - Changes are debounced, because an editor's save is several filesystem
//!   events and a restart per event is a restart storm.
//! - Directories that no edit of the project's own sources passes through —
//!   `node_modules`, version-control and cache directories — are ignored, so a
//!   dependency install does not look like an edit.
//! - Interrupting the watcher terminates the child; a run never outlives the
//!   watcher that started it.
//!
//! # See also
//! - [`crate::PermissionFlags`] defines the CLI permission switches.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode};
use std::sync::mpsc;
use std::time::Duration;

use clap::Args;
use notify::{RecursiveMode, Watcher as _};

use crate::output::stderrln;
use crate::{OtterError, PermissionFlags};

/// How long a burst of filesystem events is allowed to settle before a
/// restart. Long enough to absorb one editor save, short enough to feel
/// immediate.
const DEBOUNCE: Duration = Duration::from_millis(120);

/// Directory names a project edit never passes through.
const IGNORED_DIRECTORIES: &[&str] = &["node_modules", ".git", ".otter", "target", "dist"];

/// Arguments for a restart-on-change run.
#[derive(Debug, Args)]
pub(crate) struct WatchArgs {
    /// Directory to watch. Defaults to the working directory.
    #[arg(long)]
    dir: Option<PathBuf>,
    /// File, package script or local binary followed by its arguments.
    #[arg(required = true, num_args = 1.., trailing_var_arg = true, allow_hyphen_values = true)]
    target: Vec<String>,
}

/// Run `args.target`, restarting it whenever a watched source file changes.
pub(crate) fn run_watch(args: WatchArgs, perms: &PermissionFlags) -> Result<ExitCode, OtterError> {
    let root = match &args.dir {
        Some(dir) => dir.clone(),
        None => std::env::current_dir().map_err(|err| crate::pm_config_error(err.to_string()))?,
    };
    let executable =
        std::env::current_exe().map_err(|err| crate::pm_config_error(err.to_string()))?;

    let (sender, receiver) = mpsc::channel::<notify::Event>();
    let mut watcher = otter_node::PlatformWatcher::new(
        move |result: notify::Result<notify::Event>| {
            // A watcher error is not worth stopping a development loop over;
            // the next event still arrives, and a missed one costs one manual
            // restart.
            if let Ok(event) = result {
                let _ = sender.send(event);
            }
        },
        notify::Config::default(),
    )
    .map_err(|err| crate::pm_config_error(err.to_string()))?;
    watcher
        .watch(&root, RecursiveMode::Recursive)
        .map_err(|err| crate::pm_config_error(err.to_string()))?;

    let mut command = target_command(&executable, &args, perms);
    let mut spawn = || {
        command
            .spawn()
            .map_err(|err| crate::pm_config_error(err.to_string()))
    };
    let mut child = spawn()?;
    while let Ok(first) = receiver.recv() {
        // The burst ends once no event follows the last one within the
        // debounce window.
        let mut changed = touches_source(&root, &first);
        while let Ok(event) = receiver.recv_timeout(DEBOUNCE) {
            changed |= touches_source(&root, &event);
        }
        if !changed {
            continue;
        }
        stderrln!("restarting: file change detected");
        terminate(&mut child);
        child = spawn()?;
    }
    terminate(&mut child);
    Ok(ExitCode::SUCCESS)
}

fn target_command(executable: &Path, args: &WatchArgs, perms: &PermissionFlags) -> Command {
    let mut command = Command::new(executable);
    if perms.sandbox {
        command.arg("--sandbox");
    }
    if perms.allow_all {
        command.arg("--allow-all");
    }
    for (name, value) in [
        ("allow-read", &perms.allow_read),
        ("deny-read", &perms.deny_read),
        ("allow-write", &perms.allow_write),
        ("deny-write", &perms.deny_write),
        ("allow-net", &perms.allow_net),
        ("deny-net", &perms.deny_net),
        ("allow-env", &perms.allow_env),
        ("deny-env", &perms.deny_env),
        ("allow-run", &perms.allow_run),
        ("deny-run", &perms.deny_run),
        ("allow-ffi", &perms.allow_ffi),
        ("deny-ffi", &perms.deny_ffi),
    ] {
        if let Some(value) = value {
            command.arg(format!("--{name}={value}"));
        }
    }
    command.args(["run", "--"]).args(&args.target);
    command
}

fn terminate(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn touches_source(root: &Path, event: &notify::Event) -> bool {
    event.paths.iter().any(|path| is_watched_path(root, path))
}

/// `true` when a changed path is one an edit of the project's own sources
/// would produce.
fn is_watched_path(root: &Path, path: &Path) -> bool {
    let relative = path.strip_prefix(root).unwrap_or(path);
    for component in relative.components() {
        let std::path::Component::Normal(part) = component else {
            continue;
        };
        let part = part.to_string_lossy();
        if IGNORED_DIRECTORIES.contains(&part.as_ref()) {
            return false;
        }
    }
    // A directory event carries no extension and says nothing on its own; a
    // file inside it produces its own event.
    path.extension().is_some_and(|extension| {
        matches!(
            extension.to_string_lossy().as_ref(),
            "ts" | "mts"
                | "cts"
                | "tsx"
                | "js"
                | "mjs"
                | "cjs"
                | "jsx"
                | "json"
                | "jsonc"
                | "json5"
                | "yaml"
                | "yml"
                | "toml"
                | "xml"
                | "txt"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn parse_restart(args: &[&str]) -> (PermissionFlags, crate::RunArgs) {
        let cli = crate::Cli::try_parse_from(args).unwrap();
        let Some(crate::Command::Watch(watch)) = cli.command else {
            panic!("expected watch");
        };
        let child = target_command(Path::new("otter"), &watch, &cli.perms);
        let parsed = crate::Cli::try_parse_from(
            std::iter::once(child.get_program()).chain(child.get_args()),
        )
        .unwrap();
        let Some(crate::Command::Run(run)) = parsed.command else {
            panic!("expected run");
        };
        (parsed.perms, run)
    }

    #[test]
    fn watch_preserves_grants_and_separates_script_flags() {
        let (perms, run) = parse_restart(&[
            "otter",
            "--allow-read=one,two",
            "watch",
            "--deny-read=one/private",
            "--allow-net",
            "app.js",
            "--allow-all",
            "--sandbox",
        ]);
        assert_eq!(perms.allow_read.as_deref(), Some("one,two"));
        assert_eq!(perms.deny_read.as_deref(), Some("one/private"));
        assert_eq!(perms.allow_net.as_deref(), Some("*"));
        assert!(!perms.allow_all && !perms.sandbox);
        assert_eq!(run.target, "app.js");
        assert_eq!(run.args, ["--allow-all", "--sandbox"]);
    }

    #[test]
    fn watch_preserves_sandbox_even_for_flag_like_targets() {
        let (perms, run) = parse_restart(&[
            "otter",
            "--sandbox",
            "watch",
            "--",
            "--allow-all",
            "--allow-ffi",
        ]);
        assert!(perms.sandbox);
        assert!(!perms.allow_all && !perms.names_any_permission());
        assert_eq!(run.target, "--allow-all");
        assert_eq!(run.args, ["--allow-ffi"]);
    }

    #[test]
    fn watch_forwards_only_explicit_trust() {
        let (perms, _) = parse_restart(&["otter", "watch", "app.js", "--allow-all"]);
        assert!(!perms.sandbox && !perms.allow_all && !perms.names_any_permission());
        let (perms, _) = parse_restart(&["otter", "--allow-all", "watch", "app.js"]);
        assert!(perms.allow_all);
    }

    #[test]
    fn project_sources_are_watched() {
        let root = Path::new("/project");
        assert!(is_watched_path(root, Path::new("/project/src/index.ts")));
        assert!(is_watched_path(root, Path::new("/project/config.yaml")));
        assert!(is_watched_path(root, Path::new("/project/feed.xml")));
        assert!(is_watched_path(root, Path::new("/project/package.json")));
    }

    #[test]
    fn installed_and_generated_directories_are_not_watched() {
        let root = Path::new("/project");
        assert!(!is_watched_path(
            root,
            Path::new("/project/node_modules/left-pad/index.js")
        ));
        assert!(!is_watched_path(root, Path::new("/project/.git/HEAD")));
        assert!(!is_watched_path(root, Path::new("/project/dist/bundle.js")));
    }

    #[test]
    fn files_that_are_not_sources_are_not_watched() {
        let root = Path::new("/project");
        assert!(!is_watched_path(root, Path::new("/project/README.md")));
        assert!(!is_watched_path(root, Path::new("/project/src")));
        assert!(!is_watched_path(root, Path::new("/project/image.png")));
    }
}
